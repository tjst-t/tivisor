"""The tests of `scripts/systemd-tests.sh variables`: VMs that keep their UEFI variables.

scripts/systemd-tests-in-vm.py runs this in its VM, and has everything that both kinds of VMs need.
"""

import hashlib
import os
import re
import shutil
import signal
import subprocess
import threading
import time
from pathlib import Path

import __main__ as base
from __main__ import (ADMIN, BLOCK, CONTINUE, FROM_DISK, HOME, LEAVE, LEFT, REMOVE, SAVE, SCRIPT, SOURCE,
                      STATE, TIVISOR, UNITS, Shell, check, documented, follow, must, places, run, say,
                      show, start, state, wait, wait_end)

PROGRAMS = "target/release/tivisor-launch"
CREATE = "disk.raw --variables"
STOP = "systemctl stop tivisor-launch@vm1"
KEEPER = "/usr/local/bin/tivisor-variables"
PRIVILEGES = 1 << 6 | 1 << 7 | 1 << 21  # CAP_SETGID, CAP_SETUID, CAP_SYS_ADMIN
NOT_RUN = "the guest has not run this time"


class Vm(base.Vm):
    """One VM that keeps its variables. `tivisor-vm create` has made it."""

    def __init__(self, name):
        super().__init__(name)
        self.vmm = f"tivisor-{name}"
        # Whoever controls the VM.
        self.user = f"tiop-{name}"
        self.keeper = f"tivars-{name}"
        self.unit = f"tivisor-launch@{name}.service"
        self.restore = f"tivisor-launch-restore@{name}.service"
        self.settings = UNITS / f"{self.unit}.d"
        self.restore_settings = UNITS / f"{self.restore}.d"
        self.disk = self.directory / "disks/disk.raw"
        self.store = self.directory / "variables"

    def boots(self):
        """What the UEFI variable has said at each start of the guest."""
        return [int(number) for number in re.findall(r"GUEST boots (\d+)", self.text())]

    def processes(self, unit):
        """The numbers of all processes of the service, and their names."""
        group = show(unit, "ControlGroup")
        found = {}
        if group:
            try:
                for pid in Path(f"/sys/fs/cgroup{group}/cgroup.procs").read_text().split():
                    found[int(pid)] = Path(f"/proc/{pid}/comm").read_text().strip()
            except OSError:
                pass
        return found

    def has_no_process(self):
        numbers = {must("id", "-u", user).strip() for user in (self.vmm, self.user, self.keeper)}
        for path in Path("/proc").glob("[0-9]*/status"):
            try:
                if re.search(r"Uid:\s+(\d+)", path.read_text())[1] in numbers:
                    return False
            except OSError:
                pass
        return True

    def everything(self):
        """What must not change when a start is refused."""
        def content(path):
            digest = hashlib.sha256()
            with open(path, "rb") as file:
                while part := file.read(1 << 22):
                    digest.update(part)
            return digest.hexdigest()

        found = {"disk": (self.disk.stat().st_mtime_ns, self.disk.stat().st_blocks)}
        for directory in (self.store, self.directory / "ownership"):
            for path in sorted(directory.glob("*")):
                # Only a lock.
                if path.name != "lock":
                    found[str(path)] = content(path)
        for path in self.directory.glob("*/state"):
            found["saved"] = content(path)
        return found


vm = Vm("vm1")
settings = vm.settings / "vm.conf"


def network():
    for command in ("tuntap add vm1 mode tap user tivisor-vm1 vnet_hdr", "address add 10.0.0.1/24 dev vm1",
                    "link set vm1 up"):
        must("ip", *command.split())


def is_up(what, before, unit=None):
    """Waits until the guest has started more often than before. If one of its changes of the variable was
    lost, it would say the same number twice. It can be killed before it has said a number."""
    wait(lambda: len(vm.boots()) > before, 400)
    found = vm.boots()
    check(what, len(found) > before and all(a < b for a, b in zip(found, found[1:]))
          and state(unit or vm.unit) == "active", found, vm.text()[-800:], vm.why())
    # The service of the guest that reacts to the power button starts at about this time.
    time.sleep(8)


def is_active(what, unit=None):
    """Directly after a start: it is still there after some seconds."""
    unit = unit or vm.unit
    time.sleep(6)
    good = state(unit) == "active" and wait(lambda: "running" in vm.command("status").stdout, 60)
    check(what, good, vm.why())


def is_refused(what, words=(CONTINUE,), text=NOT_RUN):
    """The commands say so, and have changed nothing."""
    before = vm.everything()
    for word in words:
        code, seen = follow(vm, word)
        check(f"{what}: {word}", code == 1 and text in seen, code, seen)
        check(f"{what}: nothing has changed", vm.everything() == before and vm.has_no_process(),
              before, vm.everything(), vm.why())


def set_up():
    say(f"== {must('uname', '-r').strip()}, {must('systemctl', '--version').splitlines()[0]}")
    base.set_up_admin()
    for source, target in (("tivisor-launch", "target/release"), ("tivisor-variables", "target/release"),
                           ("OVMF-variables.fd", ".tmp/firmware"), ("OVMF-variables.fd.info", ".tmp/firmware"),
                           ("vm-variables.conf", "examples/systemd")):
        shutil.copy(SOURCE / source, HOME / target)
    # The VM has no network and no tools to build it. The image is there already.
    (HOME / "scripts").mkdir()
    (HOME / "scripts/build-firmware.sh").write_text("#!/bin/sh\necho already present\n")
    (HOME / "scripts/build-firmware.sh").chmod(0o755)
    disk = HOME / "disk.raw"
    must("dd", f"if={BLOCK}", f"of={disk}", "bs=1M", "conv=sparse", "status=none")
    must("dd", f"if={SOURCE}/partitions", f"of={disk}", "conv=notrunc", "status=none")
    must("chown", "-R", f"{ADMIN}:{ADMIN}", str(HOME))
    must("modprobe", "tun")

    say("== the commands of docs/systemd.md")
    shell = Shell(HOME)
    code, text = shell.run(documented("sudo install -m 755 target/release/tivisor /usr"))
    check("the programs for all VMs", code == 0, text)
    code, text = shell.run(documented(CREATE).splitlines()[0])
    check("no VM without the other programs", code == 1 and "there is no program" in text
          and not vm.directory.exists() and not vm.settings.exists(), text)
    code, text = shell.run(documented(PROGRAMS))
    check("the other programs", code == 0, text)
    code, text = shell.run(documented(CREATE))
    check("create, start and status", code == 0 and "the VM vm1 is ready" in text, text, vm.why())
    is_active("the VM runs")
    disk.unlink()
    must("fstrim", "/")
    for unit in (vm.unit, vm.restore):
        result = run("systemd-analyze", "verify", unit)
        check(f"verify {unit}", not result.returncode and not result.stderr, result.stderr)
    say("     " + run("systemd-analyze", "security", vm.unit).stdout.strip().splitlines()[-1])

    say("== users, files and privileges")
    numbers = {name: int(must("id", "-u", user)) for name, user in
               (("tivisor", vm.vmm), ("tivisor-variabl", vm.keeper))}
    found = vm.processes(vm.unit)
    check("TiVisor and the process with the variables", sorted(found.values()) == sorted(numbers), found)
    for pid, name in found.items():
        for task in Path(f"/proc/{pid}/task").iterdir():
            text = (task / "status").read_text()
            values = {key: re.search(rf"{key}:\s*(.*)", text)[1].split() for key in
                      ("Uid", "CapInh", "CapPrm", "CapEff", "CapBnd", "CapAmb", "NoNewPrivs", "Seccomp")}
            good = (values["Uid"] == [str(numbers.get(name))] * 4
                    and all(int(values[key][0], 16) == 0 for key in ("CapInh", "CapPrm", "CapEff", "CapAmb"))
                    and int(values["CapBnd"][0], 16) == PRIVILEGES
                    and values["NoNewPrivs"] == ["1"] and values["Seccomp"] == ["2"])
            if not good:
                check(f"{name} has no privileges", False, values)
                break
        else:
            check(f"{name} has no privileges", True)
        networks = os.listdir(f"/proc/{pid}/net") if name == "tivisor" else []
        check(f"{name} has no network", os.readlink(f"/proc/{pid}/ns/net") != os.readlink("/proc/1/ns/net"),
              networks)
    modes = {str(path.relative_to(vm.directory)): (path.owner(), oct(path.stat().st_mode & 0o7777))
             for path in (vm.directory, vm.disk.parent, vm.disk, vm.store, vm.directory / "ownership")}
    check("the owners of the files", modes == {
        ".": ("root", "0o711"), "disks": (vm.vmm, "0o700"), "disks/disk.raw": (vm.vmm, "0o600"),
        "variables": (vm.keeper, "0o700"), "ownership": (vm.vmm, "0o700")}, modes)
    for user, path in ((vm.user, vm.disk.parent), (vm.user, vm.store), (vm.vmm, vm.store),
                       (vm.keeper, vm.disk.parent)):
        result = run("runuser", "-u", user, "--", "ls", str(path))
        check(f"{user} cannot open {path.name}", result.returncode != 0, result.stdout)
    result = run("runuser", "-u", vm.vmm, "--", TIVISOR, "status", "--api", vm.api)
    check("the user of TiVisor cannot control the VM", result.returncode == 1, result.stdout)
    # Without its settings, this guest needs minutes to start.
    code, text = shell.run(documented(STOP))
    check("the documented stop", code == 0 and wait_end(vm.unit) and vm.has_no_process(), text, vm.why())


def change(old, new):
    text = settings.read_text()
    assert text.count(old) == 1, (old, text)
    settings.write_text(text.replace(old, new))
    must("systemctl", "daemon-reload")


def missing_lines():
    """The settings for the network interface and another disk, first without a line that they need."""
    say("== lines that are missing in vm.conf")
    network()
    vm.log.write_text("")
    vm.record(f"StandardOutput=append:{vm.log}")
    seed = Path("/var/lib/seed.iso")
    must("install", "-o", vm.vmm, "-m", "600", str(SOURCE / "seed.iso"), str(seed))
    [nic] = re.findall(r"--nic-with [^\"]*", (SOURCE / "systemd.md").read_text())
    nic = nic.replace("MAC", "52:54:00:12:34:56").strip()
    change("/disks/disk.raw\"", f"/disks/disk.raw --read-only-disk {seed} {nic}\"")
    devices = 'Environment="TIVISOR_DEVICES=--tap lan=vm1"'

    def fails(what, *texts):
        before = vm.everything()
        code, seen = follow(vm, FROM_DISK)
        check(what, code == 1 and "the guest has not run" in seen and all(text in seen for text in texts)
              and vm.everything() == before and vm.has_no_process(), seen)
        for line in seen.splitlines():
            if "error" in line or "hint" in line:
                say("     " + line[:300])

    fails("without TIVISOR_DEVICES", "lan")
    settings.write_text(settings.read_text() + devices + "\n")
    must("systemctl", "daemon-reload")
    fails("without DeviceAllow= for the tap", "/dev/net/tun", "Operation not permitted")
    settings.write_text(settings.read_text() + "DeviceAllow=/dev/net/tun rw\n")
    other = Path("/var/lib/other.raw")
    must("truncate", "-s", "8M", str(other))
    must("chown", vm.vmm, str(other))
    change("/disks/disk.raw --read", f"/disks/disk.raw --disk {other} --read")
    fails("without ReadWritePaths= for a disk", str(other), "Read-only file system")
    change(f"--disk {other} ", "")
    must("ip", "link", "delete", "vm1")
    fails("without the tap", "vm1")
    network()


def start_again():
    """A start directly after each way in which a VM can end."""
    say("== start again at once")
    code, text = follow(vm, FROM_DISK)
    check("the first start", code == 0 and "It is running" in text, text)
    is_up("the guest runs", 0)
    for number in range(3):
        boots = len(vm.boots())
        result = run("systemctl", "restart", vm.unit)
        check(f"systemctl restart, {number + 1}", result.returncode == 0, result.stderr, vm.why())
        is_active("the VM runs")
        is_up("with the variable of the last start", boots)
    for number in range(2):
        boots = len(vm.boots())
        result = vm.command("power-button")
        good = result.returncode == 0 and wait(lambda: state(vm.unit) != "active", 100)
        check(f"the guest turns its power off, {number + 1}", good and start(vm.unit).returncode == 0,
              result.stderr, vm.why())
        is_active("the VM runs")
        is_up("with the variable of the last start", boots)
    for kind, names in (("TiVisor", ["tivisor"]), ("the process with the variables", ["tivisor-variabl"]),
                        ("both processes", ["tivisor", "tivisor-variabl"])):
        for number in range(3):
            boots = len(vm.boots())
            pids = [pid for pid, name in vm.processes(vm.unit).items() if name in names]
            for pid in pids:
                os.kill(pid, signal.SIGKILL)
            wait_end(vm.unit)
            result = start(vm.unit)
            check(f"{kind} killed, {number + 1}", len(pids) == len(names) and result.returncode == 0,
                  pids, result.stderr, vm.why())
            is_active("the VM runs")
        is_up("with the variable of the last start", boots)
        text = base.journal(vm.unit)
        check("a warning about the end before", "warning" in text, text)
    must("systemctl", "stop", vm.unit)
    # As a guest that turns its power off while the host waits.
    check("it has ended normally", vm.end() == base.GOOD and vm.has_no_process(), vm.end(), vm.why())


def save_and_continue():
    say("== save and continue")
    boots = len(vm.boots())
    must("systemctl", "start", vm.unit)
    is_up("the guest runs", boots)
    boots = len(vm.boots())
    counts = vm.counts()
    for number in range(2):
        code, text = follow(vm, SAVE)
        check("save", code == 0 and "is saved, and its service has ended" in text
              and "saved" in places(vm) and vm.has_no_process(), text, vm.why())
        result = start(vm.unit)
        check("a normal start is refused", result.returncode != 0 and "saved" in places(vm))
        code, text = follow(vm, CONTINUE)
        check("continue", code == 0 and "the saved VM is back" in text, text, vm.why())
        check("the same guest runs on", vm.runs_on() and len(vm.counts()) == len(counts)
              and len(vm.boots()) == boots, vm.text()[-500:])
        base.delete_old(vm)
    result = vm.command("reset")
    check("reset", result.returncode == 0, result.stderr)
    is_up("the variable is still there after a restore and a reset", boots, vm.restore)
    code, text = follow(vm, SAVE)
    check("save", code == 0, text)


def restores_that_fail():
    say("== a restore that ends before the guest runs")

    def can_continue(what):
        """It has failed, nothing is left, and the same command tries it again."""
        check(f"{what}: no process is left", vm.has_no_process() and not Path(vm.api).exists(), vm.why())
        result = start(vm.unit)
        check(f"{what}: no start from the beginning", result.returncode != 0, result.stderr)

    # tivisor-launch cannot start the process with the variables.
    os.rename(KEEPER, KEEPER + ".aside")
    is_refused("a program is missing")
    os.rename(KEEPER + ".aside", KEEPER)
    must("ip", "link", "delete", "vm1")
    is_refused("no tap")
    network()
    can_continue("no tap")

    # It does not answer while it gets the variables.
    before = vm.everything()
    result = []
    thread = threading.Thread(target=lambda: result.append(follow(vm, CONTINUE)))
    thread.start()
    stopped = []

    def stop_it():
        for pid, name in vm.processes(vm.restore).items():
            if name == "tivisor-variabl":
                os.kill(pid, signal.SIGSTOP)
                stopped.append(pid)
        return stopped

    end = time.monotonic() + 60
    while not stop_it() and time.monotonic() < end:
        pass
    check("it does not answer", stopped and state(vm.restore) == "active", stopped)
    outcome = start(vm.unit)
    check("no other start meanwhile", outcome.returncode != 0, outcome.stderr)
    code, text = follow(vm, FROM_DISK)
    check("no start from the disk meanwhile", code == 1 and "nothing was changed" in text, text)
    thread.join()
    code, text = result[0]
    check("the restore ends", code == 1 and NOT_RUN in text and vm.everything() == before, text)
    can_continue("no answer")

    # A signal at different moments of the start.
    for delay in (0.0, 0.05, 0.1, 0.15, 0.2, 0.3, 0.5):
        size = len(vm.text())
        outcome = start(vm.restore)
        time.sleep(delay)
        must("systemctl", "stop", vm.restore)
        check(f"stopped after {delay} seconds: no process is left", outcome.returncode == 0
              and vm.has_no_process(), outcome.stderr, vm.why())
        has_run = len(vm.text()) != size
        say(f"     {vm.end()}, the guest has {'' if has_run else 'not '}run")
        code, text = follow(vm, CONTINUE)
        # The guest cannot react to the button so soon, or it has turned the power off.
        if code == 0:
            check("the saved VM is back", vm.runs_on() and not has_run, text)
            time.sleep(3)
            code, text = follow(vm, SAVE)
            check("save", code == 0, text, vm.why())
        else:
            check("it can have run, so the record refuses the saved VM", NOT_RUN in text, text)
            boots = len(vm.boots())
            code, text = follow(vm, FROM_DISK)
            check("it starts from the disk", code == 0, text)
            is_up("the guest runs", boots)
            code, text = follow(vm, SAVE)
            check("save", code == 0, text, vm.why())
        base.delete_old(vm)

    # The same while the command waits.
    process = base.begin(vm, CONTINUE)
    wait(lambda: state(vm.restore) == "active", 30)
    must("systemctl", "stop", vm.restore)
    text = process.communicate(timeout=300)[0]
    check("the command does not say that the VM is back", process.returncode == 1 and "perhaps run" in text
          and "is back" not in text, process.returncode, text)


def ran_and_killed():
    """The guest runs after a restore that no command has seen, so `restored` is still there. Whatever
    happens then, this data must never be used again."""
    say("== a guest that has run with the saved data")
    for kind, names in (("TiVisor is killed", ["tivisor"]),
                        ("the process with the variables is killed", ["tivisor-variabl"])):
        run_from_saved()
        for pid, name in vm.processes(vm.restore).items():
            if name in names:
                os.kill(pid, signal.SIGKILL)
        wait_end(vm.restore)
        say(f"     {vm.end()}")
        is_refused(kind, (CONTINUE, CONTINUE))
    run_from_saved()
    say("== the host has a power failure")
    os.sync()
    Path("/proc/sys/kernel/sysrq").write_text("1")
    Path("/proc/sysrq-trigger").write_text("b")
    time.sleep(60)


def run_from_saved():
    """A new saved VM, which continues without the command."""
    boots = len(vm.boots())
    code, text = follow(vm, FROM_DISK)
    check("the VM starts from its disk", code == 0, text, vm.why())
    base.delete_old(vm)
    is_up("the guest runs", boots)
    code, text = follow(vm, SAVE)
    check("save", code == 0, text, vm.why())
    result = start(vm.restore)
    check("it continues", result.returncode == 0 and vm.runs_on() and places(vm).count("restored") == 1,
          result.stderr, places(vm), vm.why())
    time.sleep(3)


def after_the_power_failure():
    say("== the host has started again")
    # The first tests of this machine have the names of the last ones.
    network()
    check("nothing has started the VM", state(vm.unit) == "inactive" and state(vm.restore) == "inactive")
    result = start(vm.unit)
    check("no start from the beginning", result.returncode != 0, result.stderr)
    is_refused("after the power failure", (CONTINUE, CONTINUE))
    code, text = follow(vm, FROM_DISK)
    check("it starts from the disk", code == 0 and "It is running" in text, text, vm.why())
    base.delete_old(vm)
    # The log is not a part of the VM, and has perhaps lost its end.
    check("the guest runs", vm.runs_on(400), vm.why())
    time.sleep(8)


def old_store():
    say("== an older copy of the variables")
    code, text = Shell(HOME).run(documented(STOP))
    check("stop", code == 0 and vm.has_no_process(), text, vm.why())
    copy = STATE / "variables"
    must("cp", "-a", str(vm.store), str(copy))
    vm.log.write_text("")
    must("systemctl", "start", vm.unit)
    check("the guest changes them", wait(lambda: len(vm.boots()) == 1, 400), vm.why())
    time.sleep(8)
    code, text = follow(vm, SAVE)
    check("save", code == 0, text)
    new = vm.directory / "variables.new"
    vm.store.rename(new)
    must("cp", "-a", str(copy), str(vm.store))
    is_refused("the older copy", (FROM_DISK, CONTINUE), "the guest has not run")
    check("the saved VM has its name", places(vm).count("saved") == 1, places(vm))
    shutil.rmtree(vm.store)
    is_refused("no store", (FROM_DISK, CONTINUE), "the guest has not run")
    new.rename(vm.store)
    record = vm.directory / "ownership/record"
    record.rename(STATE / "record")
    is_refused("no record", (FROM_DISK,), "nothing was changed")
    (STATE / "record").rename(record)
    code, text = follow(vm, CONTINUE)
    check("with the right ones, the saved VM is back", code == 0 and vm.runs_on(), text)
    code, text = follow(vm, SAVE)
    check("save", code == 0, text)
    base.delete_old(vm)
    code, text = follow(vm, FROM_DISK)
    check("a start from the disk", code == 0, text)
    base.delete_old(vm)
    check("the variables are the newest ones", wait(lambda: len(vm.boots()) == 2, 400)
          and vm.boots()[1] == vm.boots()[0] + 1, vm.boots())
    time.sleep(8)


def process_left():
    """systemd gives up waiting for the last process, as for one that hangs in the kernel."""
    say("== a service that has failed while a process is left")
    limits = "[Service]\nKillSignal=SIGCONT\nSendSIGKILL=no\nTimeoutStopSec=2\n"

    def leave(unit, user):
        """Ends the VM, but not a process of this user in its group."""
        directory = Path(f"/run/systemd/system/{unit}.d")
        directory.mkdir(parents=True)
        (directory / "zz-left.conf").write_text(limits)
        must("systemctl", "daemon-reload")
        group = Path("/sys/fs/cgroup" + show(unit, "ControlGroup"))
        process = subprocess.Popen(["setpriv", "--reuid", user, "--regid", user, "--clear-groups",
                                    "sleep", "3000"])
        time.sleep(0.5)
        (group / "cgroup.procs").write_text(str(process.pid))
        must("systemctl", "kill", "--signal=KILL", "--kill-whom=main", unit)
        wait_end(unit)
        check(f"{unit} has failed, and a process of {user} is left", state(unit) == "failed"
              and vm.processes(unit) == {process.pid: "sleep"} and not Path(vm.api).exists(),
              state(unit), vm.processes(unit))
        # As the real settings.
        shutil.rmtree(directory)
        must("systemctl", "daemon-reload")
        return process

    def refused(unit, words):
        before = vm.everything()
        for word in words:
            code, text = follow(vm, word)
            check(f"refused: {word}", code == 1 and "still has a process" in text and "nothing was changed" in text
                  and vm.everything() == before, text)
        code, text = follow(vm, LEAVE)
        check("the documented command before the next one", code == 0, text)
        code, text = follow(vm, LEFT)
        check("the documented command shows it", code == 0 and unit.split("@")[0] in text, text)

    def end(process):
        process.kill()
        process.wait()
        check("then no process is left", wait(vm.has_no_process, 10))
        code, text = follow(vm, LEFT)
        check("the documented command shows none", code == 0 and text.split() == [str(vm.directory)], text)

    for user in (vm.vmm, vm.keeper, vm.user):
        process = leave(vm.unit, user)
        refused(vm.unit, (SAVE, CONTINUE, FROM_DISK, REMOVE))
        if user != vm.user:
            result = start(vm.unit)
            good = result.returncode == 0 and wait_end(vm.unit) and show(vm.unit, "ExecMainStatus") == "1"
            check("systemctl start is refused too", good, vm.why())
            say(f"     and the process is {'killed' if process.poll() is not None else 'still there'}")
        end(process)
        code, text = follow(vm, FROM_DISK)
        check("then the VM starts", code == 0, text, vm.why())
        time.sleep(5)
    code, text = follow(vm, SAVE)
    check("save", code == 0, text, vm.why())
    code, text = follow(vm, CONTINUE)
    check("continue", code == 0, text, vm.why())
    process = leave(vm.restore, vm.keeper)
    # As if the command had not seen it.
    [old] = vm.directory.glob("old-*-restored")
    old.rename(vm.directory / "restored")
    refused(vm.restore, (CONTINUE, FROM_DISK, REMOVE))
    end(process)
    is_refused("the guest has run")
    code, text = follow(vm, FROM_DISK)
    check("the VM starts from its disk", code == 0, text)
    code, text = Shell(HOME).run(documented(STOP))
    check("stop", code == 0, text)


def removal():
    say("== remove")
    code, text = follow(vm, REMOVE)
    users = [user for user in (vm.vmm, vm.user, vm.keeper) if run("id", user).returncode == 0]
    [new] = base.VMS.glob("removed-vm1-*")
    check("remove", code == 0 and not users and not vm.settings.exists() and not vm.restore_settings.exists()
          and not vm.directory.exists() and (new / "vm1/disks/disk.raw").exists()
          and (new / "vm1/variables").is_dir() and new.stat().st_mode & 0o777 == 0o700, text, users)


PHASES = [
    [set_up, missing_lines, start_again, save_and_continue, restores_that_fail, ran_and_killed],
    [after_the_power_failure, old_store, process_left, removal],
]
