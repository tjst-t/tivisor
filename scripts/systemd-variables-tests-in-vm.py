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
FIRMWARE = Path("/usr/local/share/tivisor/OVMF-variables.fd.info")
NEW_STORE = "tivisor-variables create"
SHOW_RECORD = "ownership show"
CHOOSE_STORE = "ownership set-variables"
TWO_NAMES = "tivisor saved show"
SET_ASIDE = "/vm1/old-saved"
SET_BACK = "disk.raw.new"
OLD_STORE = "/variables.new"
NEW_RECORD = "/ownership.new"
OTHER_KINDS = [UNITS / f"tivisor{part}@vm1.service.d" for part in ("", "-restore")]
PRIVILEGES = 1 << 6 | 1 << 7 | 1 << 21  # CAP_SETGID, CAP_SETUID, CAP_SYS_ADMIN
NOT_RUN = "the guest has not run this time"
# docs/systemd.md tells what to do after this one.
NOT_LAST = "the ownership record says that these saved data do not have the last state of the VM"
RESET = "tivisor reset --api"
CAN_RESET = "but a reset can start their process again"
WAITING = "Environment=TIVISOR_FAILURE_TIMEOUT="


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

    def roles(self, unit):
        """The numbers of TiVisor, `tivisor-variables keep` and its child, which uses the variables."""
        vmm = int(show(unit, "MainPID"))

        def child(pid):
            try:
                [found] = Path(f"/proc/{pid}/task/{pid}/children").read_text().split()
                return int(found)
            except (OSError, ValueError):
                return 0

        keep = child(vmm) if vmm else 0
        return vmm, keep, child(keep) if keep else 0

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


def is_active(what, unit=None):
    """Directly after a start: it is still there after some seconds."""
    unit = unit or vm.unit
    good = wait(lambda: "running" in vm.command("status").stdout) and base.stays(unit, "active", 6)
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
    check("TiVisor and the two processes with the variables",
          sorted(found.values()) == ["tivisor", "tivisor-variabl", "tivisor-variabl"]
          and sorted(found) == sorted(vm.roles(vm.unit)), found, vm.roles(vm.unit))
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
    for kind, roles in (("TiVisor", (0,)), ("the processes with the variables", (1, 2)),
                        ("all processes", (0, 1, 2))):
        for number in range(3):
            boots = len(vm.boots())
            pids = [vm.roles(vm.unit)[role] for role in roles]
            for pid in pids:
                os.kill(pid, signal.SIGKILL)
            wait_end(vm.unit)
            result = start(vm.unit)
            check(f"{kind} killed, {number + 1}", all(pids) and result.returncode == 0,
                  pids, result.stderr, vm.why())
            is_active("the VM runs")
        is_up("with the variable of the last start", boots)
        text = base.journal(vm.unit)
        check("a warning about the end before", "warning" in text, text)
    must("systemctl", "stop", vm.unit)
    # As a guest that turns its power off while the host waits.
    check("it has ended normally", vm.end() == base.GOOD and vm.has_no_process(), vm.end(), vm.why())


def waiting(seconds):
    """Sets how long the VM waits after a failure, or removes the line with None. Applies to the next start."""
    lines = [line for line in settings.read_text().splitlines() if not line.startswith(WAITING)]
    settings.write_text("\n".join(lines + ([] if seconds is None else [f"{WAITING}{seconds}"])) + "\n")
    must("systemctl", "daemon-reload")


def fail_variables(unit, what):
    """Kills the process with the variables. The VM waits, and its service still runs."""
    before = vm.roles(unit)
    os.kill(before[2], signal.SIGKILL)
    wait(lambda: "State:          failed" in vm.command("status").stdout)
    code, text = Shell(HOME).run("sudo tivisor-vm status vm1")
    check(f"{what}: the VM waits", code == 0 and CAN_RESET in text and "State:          failed" in text
          and state(unit) == "active" and vm.roles(unit)[:2] == before[:2], code, text, vm.why())
    return before


def reset_variables(unit, what):
    """The documented command, and the guest has the variable of its last start."""
    boots = len(vm.boots())
    before = vm.roles(unit)
    code, text = follow(vm, RESET)
    check(f"{what}: the documented reset", code == 0, text)
    is_up(f"{what}: the guest has its variable", boots, unit)
    after = vm.roles(unit)
    status = vm.command("status").stdout
    check(f"{what}: only the process with the variables is new", after[:2] == before[:2] and after[2]
          and "UEFI variables: active" in status, before, after, status)


def has_failed(unit, what, seconds):
    """The VM ends by itself, and the next start needs nothing else."""
    begin = time.monotonic()
    ended = wait_end(unit, seconds + 30)
    spent = time.monotonic() - begin
    good = state(unit) == "failed" and show(unit, "ExecMainStatus") == "3" and vm.has_no_process()
    check(f"{what}: the service has failed", ended and good and not Path(vm.api).exists(),
          spent, vm.end(), vm.why())
    return spent


def stop_service(unit, what):
    """Much sooner than `TimeoutStopSec=`, which is 300 seconds."""
    begin = time.monotonic()
    must("systemctl", "stop", unit)
    spent = time.monotonic() - begin
    say(f"     stopped after {spent:.1f} seconds: {vm.end()}")
    check(f"{what}: stopped in time, and no process is left", spent < 30 and vm.has_no_process()
          and not Path(vm.api).exists() and show(unit, "Result") == "exit-code", spent, vm.end(), vm.why())


def variables_fail():
    """The process with the variables fails, in a VM that was started and in one that was restored."""
    say("== the process with the variables fails")
    boots = len(vm.boots())
    must("systemctl", "start", vm.unit)
    is_up("the guest runs", boots)
    for number in range(2):
        fail_variables(vm.unit, f"failure {number + 1}")
        reset_variables(vm.unit, f"failure {number + 1}")
    check("an ownership record of a VM that runs", "in_use (" in show_record(), show_record())

    # Nobody can do something wrong while it waits.
    fail_variables(vm.unit, "the commands")
    for word, text in ((CONTINUE, "nothing was changed"), (FROM_DISK, "nothing was changed"), (REMOVE, ""),
                       (SAVE, "was not saved")):
        code, seen = follow(vm, word)
        check(f"while it waits: {word}", code == 1 and text in seen and state(vm.unit) == "active"
              and "saved" not in places(vm) and settings.exists(), code, seen, places(vm))
    result = start(vm.restore)
    check("while it waits: no restore", result.returncode != 0 and state(vm.unit) == "active", result.stderr)
    reset_variables(vm.unit, "after the commands")
    code, text = follow(vm, SAVE)
    check("it can be saved after a reset", code == 0, text, vm.why())
    code, text = follow(vm, CONTINUE)
    check("and continued", code == 0 and vm.runs_on(), text, vm.why())
    base.delete_old(vm)

    # The restored one, whose saved data have their last name already.
    fail_variables(vm.restore, "restored")
    reset_variables(vm.restore, "restored")
    fail_variables(vm.restore, "restored, and stopped")
    stop_service(vm.restore, "restored")
    boots = len(vm.boots())
    code, text = follow(vm, FROM_DISK)
    check("the documented start after it has ended", code == 0, text, vm.why())
    is_up("the guest runs", boots)

    fail_variables(vm.unit, "stopped while it waits")
    stop_service(vm.unit, "while it waits")
    boots = len(vm.boots())
    must("systemctl", "start", vm.unit)
    is_up("the guest runs after that", boots)
    # The reset cannot go on, because nobody starts the new process.
    _, keep, _ = fail_variables(vm.unit, "stopped during the reset")
    os.kill(keep, signal.SIGSTOP)
    code, text = follow(vm, RESET)
    check("the reset waits", code == 0 and wait(lambda: "resetting" in vm.command("status").stdout), text)
    stop_service(vm.unit, "during the reset")

    # Without the process that starts them, the VM goes on, and nothing can help after a failure.
    boots = len(vm.boots())
    must("systemctl", "start", vm.unit)
    is_up("the guest runs", boots)
    _, keep, serve = vm.roles(vm.unit)
    os.kill(keep, signal.SIGKILL)
    no_other = "no other process can be started for the UEFI variables any more"
    check("the VM notices it", wait(lambda: no_other in base.journal(vm.unit)), vm.why())
    check("the VM goes on", "State:          running" in vm.command("status").stdout
          and state(vm.unit) == "active", vm.why())
    os.kill(serve, signal.SIGKILL)
    has_failed(vm.unit, "without the process that starts them", 0)

    say("== the time after a failure")
    for seconds in (5, 0):
        waiting(seconds)
        boots = len(vm.boots())
        code, text = follow(vm, FROM_DISK)
        check(f"the next start, with {seconds} seconds", code == 0, text, vm.why())
        is_up("the guest runs", boots)
        os.kill(vm.roles(vm.unit)[2], signal.SIGKILL)
        spent = has_failed(vm.unit, f"{seconds} seconds", seconds)
        check("it has waited that long", seconds - 1 < spent < seconds + 20, spent)
    waiting(None)
    must("systemctl", "start", vm.unit)
    is_up("the guest runs", len(vm.boots()))
    code, text = follow(vm, SAVE)
    check("save", code == 0, text, vm.why())
    run_it = start(vm.restore)
    check("it continues", run_it.returncode == 0 and vm.runs_on(), run_it.stderr, vm.why())
    fail_variables(vm.restore, "no command has seen the restore")
    reset_variables(vm.restore, "no command has seen the restore")
    must("systemctl", "stop", vm.restore)
    is_refused("the guest has run after the reset", (CONTINUE, CONTINUE), NOT_LAST)

    for wrong in ("", "abc", "-1", "604801", "5s"):
        waiting(wrong)
        before = vm.everything()
        code, text = follow(vm, FROM_DISK)
        check(f"the time {wrong!r}: refused", code == 1 and "the guest has not run." in text and "--failure-timeout" in text
              and vm.everything() == before and vm.has_no_process(), code, text)
        # systemd only allows a few starts in a short time.
        must("systemctl", "reset-failed", vm.unit)
    waiting(None)
    boots = len(vm.boots())
    code, text = follow(vm, FROM_DISK)
    check("with the right time", code == 0, text, vm.why())
    is_up("the guest runs", boots)
    code, text = follow(vm, SAVE)
    check("save", code == 0, text, vm.why())
    for wrong in ("", "abc"):
        waiting(wrong)
        # The service gives the saved VM its other name before TiVisor refuses the value.
        is_refused(f"the time {wrong!r}", (CONTINUE, CONTINUE), "--failure-timeout")
        check("the saved VM is still there", "restored" in places(vm) or "saved" in places(vm), places(vm))
    waiting(None)
    code, text = follow(vm, CONTINUE)
    check("continue with the right time", code == 0 and "the saved VM is back" in text and vm.runs_on(),
          text, vm.why())
    must("systemctl", "stop", vm.restore)
    base.delete_old(vm)


def show_record():
    return must("runuser", "-u", vm.vmm, "--", TIVISOR, "ownership", "show", str(vm.directory / "ownership"))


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
        result = start(vm.unit)
        check("a normal start next to the restored VM is refused", result.returncode != 0
              and state(vm.unit) != "active", state(vm.unit), result.stderr)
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
        if pid := vm.roles(vm.restore)[2]:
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
        # The moment is what the test varies. Each result is good, see below.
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
    wait(lambda: state(vm.restore) == "active")
    must("systemctl", "stop", vm.restore)
    text = process.communicate(timeout=300)[0]
    check("the command does not say that the VM is back", process.returncode == 1 and "perhaps run" in text
          and "is back" not in text, process.returncode, text)


def ran_and_killed():
    """The guest runs after a restore that no command has seen, so `restored` is still there. Whatever
    happens then, this data must never be used again."""
    say("== a guest that has run with the saved data")
    for kind, roles in (("TiVisor is killed", (0,)), ("the processes with the variables are killed", (1, 2))):
        run_from_saved()
        pids = vm.roles(vm.restore)
        for role in roles:
            os.kill(pids[role], signal.SIGKILL)
        wait_end(vm.restore)
        say(f"     {vm.end()}")
        is_refused(kind, (CONTINUE, CONTINUE))
        code, text = follow(vm, SAVE)
        check(f"{kind}: save does not call it saved", code == 1 and "there is a saved VM already" in text, text)
    run_from_saved()
    say("== the host has a power failure")
    os.sync()
    Path("/proc/sys/kernel/sysrq").write_text("1")
    Path("/proc/sysrq-trigger").write_text("b")
    # The power failure ends this. Only without one, the test goes on.
    time.sleep(300)
    check("the host crashed", False)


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


def conditions():
    """`systemctl start`, without the script, when only one of the conditions of the service is not true."""
    say("== each condition of the services")
    code, text = follow(vm, SAVE)
    check("save", code == 0, text, vm.why())
    base.delete_old(vm)
    saved, restored = vm.directory / "saved", vm.directory / "restored"
    kept = STATE / "kept"
    claim = Path("/run/tivisor-vm/vm1.from-disk")

    def is_stopped(unit, what, make, undo):
        make()
        before = vm.everything()
        result = start(unit)
        # Nothing tells that no process will start. On a slow host, this can miss one.
        time.sleep(1)
        check(f"{unit.split('@')[0]} does not start: {what}", result.returncode != 0
              and "Assertion failed" in result.stderr and state(unit) != "active" and vm.has_no_process()
              and vm.everything() == before, result.returncode, result.stderr, state(unit))
        undo()

    def with_directory(unit, path):
        is_stopped(unit, str(path), path.mkdir, path.rmdir)

    def with_link(unit, path):
        is_stopped(unit, f"a link {path}", lambda: path.symlink_to("/nothing"), path.unlink)

    for unit in (vm.unit, vm.restore):
        if unit == vm.unit:
            # The record would refuse this start only later.
            saved.rename(kept)
            with_directory(unit, saved)
            with_link(unit, saved)
            mark = vm.directory / "vm"
            is_stopped(unit, "without the file `vm`", mark.unlink, mark.touch)
        else:
            is_stopped(unit, "a link for `saved`", lambda: (saved.rename(kept), saved.symlink_to(kept)),
                       lambda: (saved.unlink(), kept.rename(saved)))
            part = saved / "state.partial"
            is_stopped(unit, "a save that was interrupted", lambda: (saved / "state").rename(part),
                       lambda: part.rename(saved / "state"))
        with_directory(unit, restored)
        with_link(unit, restored)
        for name in ("discarding-saved", "discarding-restored"):
            with_directory(unit, vm.directory / name)
        for path in OTHER_KINDS:
            with_directory(unit, path)
        other = Path("/run") / (vm.restore if unit == vm.unit else vm.unit).split("@")[0]
        other.mkdir(exist_ok=True)
        with_directory(unit, other / "vm1")
        aside = settings.with_name("aside")
        is_stopped(unit, "without vm.conf", lambda: settings.rename(aside), lambda: aside.rename(settings))
        if unit == vm.unit:
            kept.rename(saved)

    say("== a start from the disk that was interrupted")
    discarding = vm.directory / "discarding-saved"
    saved.rename(discarding)
    code, text = follow(vm, SAVE)
    check("save says so", code == 1 and "was interrupted" in text and discarding.exists(), text)
    record = vm.directory / "ownership/record"
    record.rename(STATE / "record")
    code, text = follow(vm, CONTINUE)
    check("not without the record", code == 1 and "nothing was changed" in text and discarding.exists(), text)
    (STATE / "record").rename(record)
    must("sh", "-c", f"echo 'Environment=TIVISOR_CLAIM=rolled-back' >>{settings}")
    must("systemctl", "daemon-reload")
    code, text = follow(vm, CONTINUE)
    check("not with another claim", code == 1 and "TIVISOR_CLAIM" in text and "nothing was changed" in text
          and discarding.exists(), text)
    change("Environment=TIVISOR_CLAIM=rolled-back\n", "")
    code, text = follow(vm, CONTINUE)
    check("the saved VM is back", code == 0 and vm.runs_on() and not discarding.exists(), text, vm.why())
    code, text = follow(vm, SAVE)
    check("save", code == 0, text, vm.why())
    base.delete_old(vm)

    # Ctrl-C while the VM starts. It has run then, so the saved VM is too old.
    boots = len(vm.boots())
    code, text = base.interrupted(vm, FROM_DISK, lambda _: state(vm.unit) == "active")
    say(f"     {code}, {places(vm)}")
    is_up("the VM starts anyway", boots)
    code, text = follow(vm, FROM_DISK)
    check("the same command does the rest", code == 0 and "runs already" in text
          and places(vm) == ["disks", "old-TIME-saved", "ownership", "variables"], text, places(vm))
    old = next(vm.directory.glob("old-*-saved"))
    must("systemctl", "stop", vm.unit)
    # As if the command had not run again.
    old.rename(discarding)
    is_refused("the guest has run from its disk")
    code, text = follow(vm, SAVE)
    check("save does not call it saved", code == 1 and "there is a saved VM already" in text, text)
    claim.unlink(missing_ok=True)
    boots = len(vm.boots())
    code, text = follow(vm, FROM_DISK)
    check("a start from the disk", code == 0, text, vm.why())
    is_up("the guest runs", boots)
    base.delete_old(vm)


def runs_from_the_disk(data="saved"):
    """`start-from-disk` is killed after the guest has run from its disk, and before the command gives the
    saved data their last name. These data no longer fit to the disk."""
    boots = len(vm.boots())
    process = base.begin(vm, FROM_DISK)
    # It must not go on when the VM can be used, however long the guest needs to start.
    has_begun = wait(lambda: state(vm.unit) in ("activating", "active"), 60)
    os.killpg(process.pid, signal.SIGSTOP)
    is_up("the guest runs from its disk", boots)
    was_there = process.poll() is None
    os.killpg(process.pid, signal.SIGKILL)
    text = process.communicate(timeout=60)[0]
    check("the command was killed in time", has_begun and was_there
          and places(vm).count(f"discarding-{data}") == 1, text, places(vm))


def killed_after_the_guest_has_run():
    """What each command does then, with the real record. None may use the old data."""
    say("== a start from the disk that is killed after the guest has run")

    def refuses(word, text):
        before = vm.everything()
        code, seen = follow(vm, word)
        check(f"{word}: refused", code == 1 and text in seen and vm.everything() == before, code, seen)

    def gives_up():
        boots = len(vm.boots())
        code, text = follow(vm, FROM_DISK)
        check("the VM starts from its disk", code == 0 and "old-TIME-saved" in places(vm)
              and not vm.directory.joinpath("discarding-saved").exists(), text, places(vm))
        is_up("the guest runs", boots)
        base.delete_old(vm)

    def save():
        code, text = follow(vm, SAVE)
        check("save", code == 0, text, vm.why())

    def kill():
        for pid, name in vm.processes(vm.unit).items():
            if name == "tivisor":
                os.kill(pid, signal.SIGKILL)
        check("the VM has ended", wait_end(vm.unit) and vm.has_no_process(), vm.why())

    # `save`, then `continue`.
    save()
    runs_from_the_disk()
    kill()
    refuses(SAVE, "was interrupted")
    is_refused("discarding-saved", (CONTINUE, CONTINUE))
    refuses(SAVE, "there is a saved VM already")
    gives_up()

    # `continue`, with the other name.
    save()
    result = start(vm.restore)
    check("it continues", result.returncode == 0 and vm.runs_on(), result.stderr, vm.why())
    must("systemctl", "stop", vm.restore)
    check("only `restored` is left", vm.has_no_process() and places(vm).count("restored") == 1
          and places(vm).count("saved") == 0, places(vm))
    runs_from_the_disk("restored")
    must("systemctl", "stop", vm.unit)
    is_refused("discarding-restored", (CONTINUE, CONTINUE))
    gives_up()

    # `start-from-disk`.
    save()
    runs_from_the_disk()
    kill()
    gives_up()

    # The VM still runs. Only the new data can continue.
    save()
    runs_from_the_disk()
    code, text = follow(vm, CONTINUE)
    check("continue changes nothing", code == 1 and "nothing was changed" in text
          and "discarding-saved" in places(vm) and state(vm.unit) == "active", text)
    old = hashlib.sha256((vm.directory / "discarding-saved/state").read_bytes()).digest()
    save()
    new = hashlib.sha256((vm.directory / "saved/state").read_bytes()).digest()
    check("the old data have another name", old != new and "old-TIME-saved" in places(vm)
          and "discarding-saved" not in places(vm), places(vm))
    base.delete_old(vm)
    code, text = follow(vm, CONTINUE)
    check("the new ones continue", code == 0 and vm.runs_on(), text, vm.why())


def other_versions():
    """The image of the firmware is for another version, and the documented copy of the old programs."""
    say("== an update")
    code, text = follow(vm, SAVE)
    check("save", code == 0, text, vm.why())
    kept = Path("/usr/local/lib/tivisor-before-update")
    shell = Shell(HOME)
    code, text = shell.run(documented(base.KEEP_OLD))
    files = {path.name for path in (kept / "bin").iterdir()}
    units = {path.name for path in (kept / "units").iterdir()}
    check("the copy has all programs and services", code == 0
          and {"tivisor", "tivisor-launch", "tivisor-variables"} <= files
          and {f"{unit.split('@')[0]}@.service" for unit in (vm.unit, vm.restore)} <= units, text, files, units)
    text = FIRMWARE.read_text()
    source = re.search(r"(?m)^edk2 (\w+)$", text)[1]
    FIRMWARE.write_text(text.replace(source, source[::-1]))
    is_refused("an image for another version", (FROM_DISK,), "was not tested with the version of EDK II")
    code, text = shell.run(documented(PROGRAMS))
    check("the documented commands for the new version", code == 0 and source in FIRMWARE.read_text(), text)
    code, text = follow(vm, CONTINUE)
    check("the saved VM is back", code == 0 and vm.runs_on(), text, vm.why())
    shutil.rmtree(kept)
    base.delete_old(vm)


def two_names():
    """Somebody has used `mv`. The documented way finds the data that can continue."""
    say("== saved data with two names")
    code, text = follow(vm, SAVE)
    check("save", code == 0, text, vm.why())
    kept, discarding = STATE / "older", vm.directory / "discarding-saved"
    must("cp", "-a", str(vm.directory / "saved"), str(kept))
    code, text = follow(vm, CONTINUE)
    check("the saved VM is back", code == 0 and vm.runs_on(), text, vm.why())
    code, text = follow(vm, SAVE)
    check("save", code == 0, text, vm.why())
    base.delete_old(vm)
    must("mv", "-nT", str(kept), str(discarding))
    is_refused("two names", (CONTINUE, FROM_DISK, CONTINUE), "there are both")
    code, text = Shell(HOME).run(documented(TWO_NAMES))
    found = re.findall(r"(?m)^Saved VM: +(\S+)", text)
    code, text = Shell(HOME).run(documented(SHOW_RECORD))
    last = re.search(r"(?m)^Last saved VM: +(\S+)", text)
    check("the IDs tell it", len(found) == 2 and last and found[0] == last[1] != found[1], found, text)
    [aside] = re.findall(r"`(sudo mv -nT [^`]*/old-[0-9-]+-saved)`", (SOURCE / "systemd.md").read_text())
    must("sh", "-c", aside.replace("sudo ", ""))
    code, text = follow(vm, CONTINUE)
    check("the right one is back", code == 0 and vm.runs_on(), text, vm.why())
    base.delete_old(vm)


def new_store():
    say("== a new store")
    code, text = Shell(HOME).run(documented(STOP))
    check("stop", code == 0 and vm.has_no_process(), text, vm.why())
    [aside] = re.findall(r"`(sudo mv -nT [^`]*/old-variables)`", (SOURCE / "systemd.md").read_text())
    must("sh", "-c", aside.replace("sudo ", ""))
    code, text = Shell(HOME).run(documented(NEW_STORE))
    generation = text.splitlines()[-1].strip() if text.strip() else ""
    check("the store", code == 0 and re.fullmatch(r"[0-9a-f:-]+", generation), text)
    code, text = Shell(HOME).run(documented(SHOW_RECORD))
    revision = re.search(r"(?m)^Revision: +(\S+)", text)
    check("the revision", code == 0 and revision, text)
    result = start(vm.unit)
    check("not before the record knows it", wait_end(vm.unit) and vm.has_no_process()
          and show(vm.unit, "ExecMainStatus") == "1", result.stderr, vm.why())
    code, text = Shell(HOME).run(documented(CHOOSE_STORE).replace("REVISION", revision[1])
                                 .replace("GENERATION", generation))
    check("the choice", code == 0, text)
    vm.log.write_text("")
    must("systemctl", "start", vm.unit)
    check("the guest begins with new variables", wait(lambda: vm.boots() == [1], 400), vm.boots(), vm.why())
    shutil.rmtree(vm.directory / "old-variables")

    say("== a new store for a saved VM")
    code, text = follow(vm, SAVE)
    check("save", code == 0, text, vm.why())
    must("sh", "-c", aside.replace("sudo ", ""))
    code, text = Shell(HOME).run(documented(NEW_STORE))
    check("the store", code == 0, text)
    generation = text.splitlines()[-1].strip()
    code, text = Shell(HOME).run(documented(SHOW_RECORD))
    revision = re.search(r"(?m)^Revision: +(\S+)", text)
    check("the record has an ID", code == 0 and re.search(r"(?m)^Last saved VM: +[0-9a-f-]{8}", text), text)
    choose = documented(CHOOSE_STORE).replace("REVISION", revision[1]).replace("GENERATION", generation).strip()
    before = vm.everything()
    code, text = Shell(HOME).run(choose)
    check("not with a saved VM", code == 1 and vm.everything() == before, text)
    check("no normal start", start(vm.unit).returncode != 0 and vm.everything() == before, vm.why())
    [option] = re.findall(r"add `(--discard-saved)`", (SOURCE / "systemd.md").read_text())
    code, text = Shell(HOME).run(f"{choose} {option}")
    check("the choice", code == 0, text)
    check("still no normal start", start(vm.unit).returncode != 0, vm.why())
    vm.log.write_text("")
    code, text = follow(vm, FROM_DISK)
    check("a start from the disk", code == 0, text, vm.why())
    check("the guest begins with new variables", wait(lambda: vm.boots() == [1], 400), vm.boots(), vm.why())
    shutil.rmtree(vm.directory / "old-variables")
    base.delete_old(vm)


def old_store():
    say("== an older copy of the variables")
    code, text = Shell(HOME).run(documented(STOP))
    check("stop", code == 0 and vm.has_no_process(), text, vm.why())
    copy = STATE / "variables"
    must("cp", "-a", str(vm.store), str(copy))
    vm.log.write_text("")
    must("systemctl", "start", vm.unit)
    check("the guest changes them", wait(lambda: len(vm.boots()) == 1, 400), vm.why())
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


def go_back():
    """"Go back to a backup, or replace a lost record" in docs/systemd.md."""
    def stop_all():
        code, text = Shell(HOME).run(documented(STOP))
        check("stop", code == 0 and vm.has_no_process(), text, vm.why())
        code, text = Shell(HOME).run(documented(LEAVE))
        check("disable", code == 0, text)
        code, text = Shell(HOME).run(documented(LEFT))
        check("no process is left", code == 0 and text.split() == [str(vm.directory)], text)
        for number in range(2):
            code, text = follow(vm, SET_ASIDE)
            check(f"the saved data are put aside, {number + 1}", code == 0
                  and not [name for name in places(vm) if "saved" in name and name != "old-saved"
                           or name == "restored"], text, places(vm))

    def runs(what, expected):
        """The next start, and the one after a crash: only the first has a new ID."""
        vm.log.write_text("")
        code, text = follow(vm, FROM_DISK)
        said = base.record(vm.unit)
        check(f"{what}: it starts", code == 0 and "It is running" in text and base.NEW_ID in said, text, said)
        check(f"{what}: the claim is gone", not Path("/run/tivisor-vm/vm1.from-disk").exists())
        check(f"{what}: with the right variables", wait(lambda: vm.boots() == [expected], 400), vm.boots(),
              vm.why())
        for pid, name in vm.processes(vm.unit).items():
            if name == "tivisor":
                os.kill(pid, signal.SIGKILL)
        check(f"{what}: it is killed", wait_end(vm.unit) and vm.has_no_process(), vm.why())
        must("systemctl", "start", vm.unit)
        check(f"{what}: the next start is a usual one", wait(lambda: vm.boots() == [expected, expected + 1], 400)
              and base.NEW_ID not in base.record(vm.unit), vm.boots(), base.record(vm.unit))

    def generations(text):
        """What the refused start shows: that of the record, and that of the store."""
        for line in re.findall(r"(?m)(?:ownership record|store|warning): .*", text):
            say("     " + line)
        found = [re.search(rf"{word}: variables ([0-9a-f]+):([0-9a-f]+-[0-9a-f]+):([0-9a-f]+)", text)
                 for word in ("ownership record", "store")]
        return [one and one.groups() for one in found]

    def choose(generation):
        code, text = Shell(HOME).run(documented(SHOW_RECORD))
        for line in text.splitlines():
            say("     " + line)
        revision = re.search(r"(?m)^Revision: +(\S+)", text)
        code, text = Shell(HOME).run(documented(CHOOSE_STORE).replace("REVISION", revision[1])
                                     .replace("GENERATION", ":".join(generation)))
        check("the choice", code == 0, text)

    say("== the disk is set back")
    code, text = Shell(HOME).run(documented(STOP))
    check("stop", code == 0 and vm.has_no_process(), text, vm.why())
    # The disk of the host is too small for a third copy.
    other = Path("/mnt")
    must("mkfs.ext4", "-q", "-F", base.BLOCK)
    must("mount", base.BLOCK, str(other))
    backup = other / "backup.raw"
    must("cp", "--sparse=always", str(vm.disk), str(backup))
    vm.log.write_text("")
    must("systemctl", "start", vm.unit)
    check("the guest runs after the backup", wait(lambda: len(vm.boots()) == 1, 400), vm.why())
    last = vm.boots()[0]
    must("systemctl", "enable", vm.unit)
    code, text = follow(vm, SAVE)
    check("save", code == 0, text, vm.why())
    stop_all()
    check("it does not start with the host", run("systemctl", "is-enabled", vm.unit).returncode != 0)
    before = vm.disk.stat()
    code, text = follow(vm, SET_BACK, lambda block: block.replace("BACKUP", str(backup)))
    new = vm.disk.stat()
    old = vm.disk.with_name("disk.raw.~1~")
    check("the disk is the one of the backup", code == 0 and run("cmp", str(vm.disk), str(backup)).returncode == 0
          and (new.st_uid, new.st_gid, new.st_mode) == (before.st_uid, before.st_gid, before.st_mode)
          and old.stat().st_ino == before.st_ino and new.st_ino != before.st_ino
          and not (vm.directory / "disk.raw.new").exists(), text)
    old.unlink()
    must("umount", str(other))
    is_refused("the saved data and the older disk", text="nothing was changed")
    unchanged = vm.everything()
    start(vm.unit)
    check("no usual start", wait_end(vm.unit) and show(vm.unit, "ExecMainStatus") == "1"
          and vm.everything() == unchanged and vm.has_no_process(), vm.why())
    runs("the older disk", last + 1)
    base.delete_old(vm)

    say("== only an older copy of the variables is left")
    code, text = Shell(HOME).run(documented(STOP))
    check("stop", code == 0 and vm.has_no_process(), text, vm.why())
    copy = STATE / "variables-copy"
    must("cp", "-R", str(vm.store), str(copy))
    copied = vm.boots()[-1]
    vm.log.write_text("")
    must("systemctl", "start", vm.unit)
    check("the guest changes them", wait(lambda: vm.boots() == [copied + 1], 400), vm.boots(), vm.why())
    stop_all()
    [aside] = re.findall(r"`(sudo mv -nT [^`]*/old-variables)`", (SOURCE / "systemd.md").read_text())
    must("sh", "-c", aside.replace("sudo ", ""))
    code, text = follow(vm, OLD_STORE, lambda block: block.replace("COPY", str(copy)))
    check("the older copy", code == 0 and vm.store.owner() == vm.keeper and vm.store.stat().st_mode & 0o777 == 0o700
          and not (vm.directory / "variables.new").exists(), text)
    code, text = follow(vm, FROM_DISK)
    recorded, found = generations(text)
    check("it is refused, and shows both", code == 1 and "are older than those of the ownership record" in text
          and recorded and found and recorded[0] == found[0] and recorded[1] > found[1], text)
    choose(found)
    runs("the older variables", copied + 1)
    base.delete_old(vm)
    shutil.rmtree(copy)

    say("== the ownership record is lost")
    last = vm.boots()[-1]
    code, text = follow(vm, SAVE)
    check("save", code == 0, text, vm.why())
    stop_all()
    [aside] = [block for block in base.commands() if base.OLD_RECORD in block]
    must("sh", "-c", aside.replace("sudo ", ""))
    code, text = follow(vm, NEW_RECORD)
    record = vm.directory / "ownership"
    check("the new record", code == 0 and {path.owner() for path in (record, *record.iterdir())} == {vm.vmm}
          and record.stat().st_mode & 0o777 == 0o700 and not (vm.directory / "ownership.new").exists(), text)
    code, text = follow(vm, FROM_DISK)
    recorded, found = generations(text)
    check("it is refused, and shows the store", code == 1 and "ownership record: no variables" in text
          and not recorded and found, text)
    command = "sudo tivisor ownership show DIR"
    assert f"`{command}`" in (SOURCE / "systemd.md").read_text()
    code, text = Shell(HOME).run(command.replace("DIR", str(vm.directory / "old-ownership")))
    old = re.search(r"(?m)^Variables: +([0-9a-f]+):([0-9a-f]+-[0-9a-f]+):", text)
    check("the older record can be compared", code == 0 and old and old[1] == found[0] and old[2] <= found[1],
          text, found)
    choose(found)
    runs("the new record", last + 1)
    base.delete_old(vm)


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
                                    "sleep", "infinity"])
        check("it has the other user", wait(
            lambda: Path(f"/proc/{process.pid}/comm").read_text() == "sleep\n"))
        (group / "cgroup.procs").write_text(str(process.pid))
        must("systemctl", "kill", "--signal=KILL", "--kill-whom=main", unit)
        wait_end(unit)
        # systemd only waits for 2 seconds, and the processes with the variables can need longer.
        check(f"{unit} has failed, and a process of {user} is left", state(unit) == "failed"
              and wait(lambda: vm.processes(unit) == {process.pid: "sleep"}) and not Path(vm.api).exists(),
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
        check("then no process is left", wait(vm.has_no_process))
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
        check("then the VM starts", code == 0 and wait(lambda: "running" in vm.command("status").stdout),
              text, vm.why())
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
    # Also with data that must not be used any more: they are not in the way of a new VM.
    must("systemctl", "start", vm.unit)
    is_up("the guest runs", len(vm.boots()))
    code, text = follow(vm, SAVE)
    check("save", code == 0, text, vm.why())
    runs_from_the_disk()
    must("systemctl", "stop", vm.unit)
    code, text = follow(vm, REMOVE)
    users = [user for user in (vm.vmm, vm.user, vm.keeper) if run("id", user).returncode == 0]
    [new] = base.VMS.glob("removed-vm1-*")
    check("remove", code == 0 and not users and not vm.settings.exists() and not vm.restore_settings.exists()
          and not vm.directory.exists() and (new / "vm1/disks/disk.raw").exists()
          and (new / "vm1/variables").is_dir() and (new / "vm1/discarding-saved/state").exists()
          and new.stat().st_mode & 0o777 == 0o700, text, users)


PHASES = [
    [set_up, missing_lines, start_again, variables_fail, save_and_continue, restores_that_fail, ran_and_killed],
    [after_the_power_failure, conditions, killed_after_the_guest_has_run, other_versions, old_store,
     two_names, new_store, go_back, process_left, removal],
]
