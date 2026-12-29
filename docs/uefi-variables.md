# UEFI variables

**No command can use this yet.** The VMs of today do not keep their UEFI variables: each start begins with those of the firmware image. This page is for the VMs that will have a store for them.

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
2. Make sure that the VM does not run on another host, and that nobody starts it there.
3. Copy all four things to another place, each to its own directory. Do the same with all older copies that you find. Do not delete or overwrite any of them before the VM has run again and you have checked it.

### 2. Find out which ones belong together

**First the disks.** The VM has to continue from the moment of its disks, and everything else has to fit to that. The right ones are those with which the VM ran last, on any host. The only exception is that somebody has given up everything since an earlier moment on purpose, and has set all disks back to it.

**Then the others.** Answer these questions about the ones that you have now. The message has the numbers, and `tivisor ownership show DIR` prints what a record says.

| Question | How to find out |
|---|---|
| Is the **record** the last one? | It is the one that the last start of the VM has used. It is not if it comes from a backup or a snapshot, or if the VM has run on another host since then. If the message warns that it can be an older copy, find out what has happened before you go on |
| Is the **store** the one that was last used with these disks? | All generations of one store begin with the same 32 digits. After them comes the number: a larger one is newer, and the part before the `-` counts first. If two have the same number, but other digits at the end, the store was copied and both copies were used: only one of them belongs to the disks |
| Do the **saved data** fit to the disks? | `tivisor restore` prints the ID of its saved data. **To the newest disks**, only those fit that the last record names in its line `Last saved VM`. If it says `none`, there are none. **All others** only fit to disks that were set back to exactly the moment of that save |

### 3. Do what applies

Read from the top, and take the first line that is certainly true. **If you are not sure about one of its conditions, take the last line.**

| | What is true | What to do |
|---|---|---|
| **a** | The path of the store or of the record is wrong, its file system is not mounted, or it belongs to another VM | Use the right path. Start with `--ownership-claim continues` if the disks are the newest ones. If they were set back, go on with the next line |
| **b** | Somewhere there is the last record, or the store that was last used with these disks, but the command has not used it | Use these from now on, and leave the disks as they are. Start with `--ownership-claim continues` if the disks are the newest ones. If they were set back, go on with the next line |
| **c** | The message says that the VM belongs to another host, or the record is lost | [Create a new record](#create-a-new-record), if the conditions there are true. If not, the last line |
| **d** | The disks are the newest ones, but the VM has run after this record was written | The last line. Do not use any saved data that this record knows: the disks are newer than those |
| **e** | You want to continue a saved VM, and its saved data fit to the disks | [Restore it](#restore-with-the-variables-of-the-save) |
| **f** | There are no saved data that fit to the disks, or you give up what was in the memory of the guest | [Start it from its disks](#start-from-the-disks) |
| **g** | Something else, you are not sure, or TiVisor still refuses after one of the other lines | Do nothing with the VM, and keep all copies. TiVisor has no command for this case yet: it cannot choose one of several stores, cannot put an old store back in use with newer disks if it does not accept it itself, and cannot create a new store without saved data |

### Restore with the variables of the save

**Only if the saved data fit to the disks.** If the disks are the newest ones, the ID of the saved data has to be the one in the line `Last saved VM` of the last record. (A record that you have just [created](#create-a-new-record) knows none. The conditions there replace this.) Saved data with another ID are only right after all disks were set back to the moment of that save. TiVisor cannot check that.

Use `tivisor restore` with `--ownership-claim rolled-back`. The UEFI variables, with the keys and the revocation list (dbx), are then those of the save.

- If you still have the store of this VM, use that. If it is lost, create an empty directory for a new one, and start `tivisor-variables serve` with `--for-restore --new-store`. If that attempt fails, use another empty directory for the next one. Never use the old store or a copy of it after that, even if somebody finds it later.
- If somebody has changed the keys or the revocation list after the save, make this change again.

### Start from the disks

Use `tivisor run` with `--ownership-claim rolled-back`. The guest starts as after a power failure. What was in its memory at a save is lost, and none of its saved data can be used with these disks after that.

- Use the store that belongs to these disks. If the newest store that is left is older, TiVisor accepts that one with this claim, if it is from the same store and the same owner number. The keys and the revocation list are then old too: install the updates of the dbx again. Do not set the disks back for that.
- Never use the stores and the copies that you have not chosen again.

**Use `rolled-back` for this one command only**, also after a restore, and never write it into anything that starts the VM by itself. It turns off the protection against old copies.

### Create a new record

**This turns off the protection against running the VM twice, and two VMs with the same disks destroy them.** A VM with the old record and one with the new record do not notice each other. Do it only if all of this is true:

- The host that the record names, and each other host that has ever run the VM, can never start it again. It is not enough that you cannot reach a host: switch it off, or take its access to the disks away.
- These are the newest disks, or all of them were set back on purpose.
- There are saved data that fit to the disks. The new record does not know any, so you have to be certain that the VM has not run after that save, on any host. Without such saved data, take the last line of the table: a new record cannot use the old store yet.

Then:

1. Move the directory of the old record, on all hosts, to where nothing uses it to start the VM. Keep it.
2. Create a new one with `tivisor ownership create`, in another directory.
3. [Restore the VM](#restore-with-the-variables-of-the-save) with the new record, and with an empty directory for a new store. Do not use `tivisor run` before that.
