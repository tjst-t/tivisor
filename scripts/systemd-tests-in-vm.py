#!/usr/bin/python3
"""The tests of scripts/systemd-tests.sh. They run as root in its VM, which they change and restart.

Never run this anywhere else. It ends at once if the machine does not have the serial number that
scripts/systemd-tests.sh gives to its VM.
"""

import filecmp
import importlib.util
import linecache
import os
import pty
import re
import shutil
import signal
import stat
import subprocess
import sys
import textwrap
import threading
import time
import traceback
from pathlib import Path

SOURCE = Path("/srv")
STATE = Path("/var/lib/systemd-tests")
UNITS = Path("/etc/systemd/system")
VMS = Path("/var/lib/tivisor")
TIVISOR = "/usr/local/bin/tivisor"
SCRIPT = "/usr/local/sbin/tivisor-vm"
BLOCK = "/dev/disk/by-id/virtio-guest-disk"
UNIT_FILES = ("tivisor@.service", "tivisor-restore@.service", "tivisor-launch@.service",
              "tivisor-launch-restore@.service")
MIB = 1 << 20
# How a VM ends whose guest has turned the power off.
GOOD = "success exited 0, no failure"
# A normal user who may use sudo, as the reader of docs/systemd.md.
ADMIN = "admin"
HOME = Path("/home/admin/tivisor")

# scripts/systemd-tests.sh reads this too.
MARK = "tivisor-systemd-tests"
SERIAL = Path("/sys/class/dmi/id/product_serial")

out = None


def say(text):
    out.write(text + "\n")


def run(*command, **options):
    return subprocess.run(command, capture_output=True, text=True, **options)


def must(*command):
    result = run(*command)
    if result.returncode:
        raise RuntimeError(f"{command}: {result.returncode} {result.stdout} {result.stderr}")
    return result.stdout


def results():
    path = STATE / "failed"
    return int(path.read_text()) if path.exists() else 0


def check(what, is_good, *details):
    say(f"{'ok' if is_good else 'FAILED'} {what}")
    if not is_good:
        (STATE / "failed").write_text(str(results() + 1))
        for detail in details:
            for line in str(detail).splitlines()[-40:]:
                say(f"     {line}")
    return is_good


def wait(condition, seconds=120):
    """Whether the condition gets true. The time is only for a test that fails, so a slow host needs no other
    one. Says what it has waited for in vain."""
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if condition():
            return True
        time.sleep(0.2)
    if condition():
        return True
    say(f"     waited {seconds} seconds in vain, in:")
    frame = sys._getframe(1)
    while frame and frame.f_code.co_name not in ("main", "<module>"):
        code = frame.f_code
        line = linecache.getline(code.co_filename, frame.f_lineno).strip()
        say(f"     {Path(code.co_filename).name}:{frame.f_lineno}, {code.co_name}: {line}")
        frame = frame.f_back
    return False


def stays(unit, expected, seconds=3):
    """Whether the state is the expected one, and still is after some seconds. Nothing tells that nobody will
    start or end a service, so this only looks for a while. On a slow host, it can miss an error, but it
    does not fail without one."""
    end = time.monotonic() + seconds
    while state(unit) == expected:
        if time.monotonic() > end:
            return True
        time.sleep(0.2)
    return False


def show(unit, *names):
    lines = must("systemctl", "show", unit, *(f"-p{name}" for name in names)).splitlines()
    values = dict(line.split("=", 1) for line in lines if "=" in line)
    return values[names[0]] if len(names) == 1 else values


def state(unit):
    return show(unit, "ActiveState")


def start(unit):
    return run("systemctl", "start", unit)


def is_mounted(path):
    """os.path.ismount() does not notice a directory of the same file system."""
    return run("mountpoint", "-q", str(path)).returncode == 0


def journal(unit, *arguments):
    return run("journalctl", "-u", unit, "-n", "30", "--no-pager", "-o", "cat", *arguments).stdout


def wait_end(unit, seconds=120):
    return wait(lambda: state(unit) in ("inactive", "failed"), seconds)


class Vm:
    """One VM, set up as docs/systemd.md says."""

    def __init__(self, name):
        self.name = name
        self.user = f"tivisor-{name}"
        self.unit = f"tivisor@{name}.service"
        self.restore = f"tivisor-restore@{name}.service"
        self.directory = VMS / name
        self.api = f"/run/tivisor/{name}/api"
        self.settings = UNITS / f"{self.unit}.d"
        self.restore_settings = UNITS / f"{self.restore}.d"
        self.log = STATE / f"{name}.log"
        self.ends = STATE / f"{name}.ends"

    def create(self, run_arguments, both, memory, settings=""):
        must("useradd", "--system", "--user-group", "--no-create-home", "--home-dir", "/nonexistent",
             "--shell", "/usr/sbin/nologin", self.user)
        must("install", "-d", "-m", "700", "-o", self.user, "-g", self.user, str(self.directory))
        self.settings.mkdir()
        self.restore_settings.mkdir()
        text = (SOURCE / "vm.conf").read_text()
        text, runs = re.subn(r"TIVISOR_RUN=[^\n]*", lambda _: f'TIVISOR_RUN={run_arguments}"', text)
        text, boths = re.subn(r"TIVISOR_BOTH=[^\n]*", lambda _: f'TIVISOR_BOTH={both}"', text)
        text, limits = re.subn(r"MemoryMax=\S+", f"MemoryMax={memory}M", text)
        assert (runs, boths, limits) == (1, 1, 1), text
        self.add("vm.conf", text + settings)
        # The output of the guest, to see what it does.
        self.log.write_text("")
        self.record(f"StandardOutput=append:{self.log}")
        (self.directory / "vm").touch()

    def record(self, output):
        """Where the output of the guest goes. Also records how each process has ended, because
        systemd forgets that when a unit has stopped without a failure."""
        self.add("test.conf", f"[Service]\n{output}\nExecStopPost=+/bin/sh -c "
                 f"'echo $SERVICE_RESULT $EXIT_CODE $EXIT_STATUS >>{self.ends}'\n")

    def end(self):
        """How the last process has ended, and the state of its unit."""
        ends = self.ends.read_text().splitlines() if self.ends.exists() else []
        states = {state(self.unit), state(self.restore)}
        return f"{ends[-1] if ends else 'nothing'}, " + ("failed" if "failed" in states else "no failure")

    def add(self, name, text):
        (self.settings / name).write_text(text)
        link = self.restore_settings / name
        if not link.is_symlink():
            link.symlink_to(f"../{self.settings.name}/{name}")
        must("systemctl", "daemon-reload")

    def remove(self, name):
        (self.settings / name).unlink()
        (self.restore_settings / name).unlink()
        must("systemctl", "daemon-reload")

    def give(self, path):
        must("chown", f"{self.user}:{self.user}", str(path))
        os.chmod(path, 0o600)

    def text(self):
        return self.log.read_text(errors="replace")

    def client(self, *arguments):
        return run("runuser", "-u", self.user, "--", TIVISOR, *arguments)

    def command(self, command, *arguments):
        return self.client(command, "--api", self.api, *arguments)

    def save(self, *arguments):
        return self.client("save", "--api", self.api, str(self.directory / "saved"), *arguments)

    def counts(self):
        """The boots of the guest, and how far each has counted."""
        found = {}
        for boot, count in re.findall(r"GUEST ([0-9a-f]{8}) (\d+)", self.text()):
            found.setdefault(boot, []).append(int(count))
        return found

    def runs_on(self, seconds=120):
        """Whether the guest still counts. It only does this when it also reacts to its power button."""
        before = len(self.text())
        return wait(lambda: re.search(r"GUEST [0-9a-f]{8} \d+", self.text()[before:]), seconds)

    def group(self, unit=None):
        return Path("/sys/fs/cgroup" + show(unit or self.unit, "ControlGroup"))

    def number(self, file, unit=None):
        return int((self.group(unit) / file).read_text())

    def why(self):
        others = run("journalctl", "-n", "15", "--no-pager", "-o", "cat").stdout
        return "\n".join((journal(self.unit), journal(self.restore), "The last of all services:", others))


debian = Vm("debian")
small = Vm("small")
probe = Vm("probe")
block = Vm("block")


def install():
    say(f"== {must('uname', '-r').strip()}, {must('systemctl', '--version').splitlines()[0]}")
    must("install", "-m", "755", str(SOURCE / "tivisor"), TIVISOR)
    must("install", "-D", "-m", "644", str(SOURCE / "OVMF.fd"), "/usr/local/share/tivisor/OVMF.fd")
    for unit in UNIT_FILES:
        must("install", "-m", "644", str(SOURCE / unit), str(UNITS / unit))
    must("install", "-m", "755", str(SOURCE / "tivisor-vm"), SCRIPT)
    must("install", "-d", "-m", "755", str(VMS))
    for name in ("vmlinuz", "guest.cpio.gz", "seed.iso"):
        must("install", "-m", "644", str(SOURCE / name), str(VMS / name))
    must("modprobe", "tun")
    set_up_admin()

    must("ip", "link", "set", "lo", "up")
    debian.create(
        "--firmware /usr/local/share/tivisor/OVMF.fd --cpus 2 --memory-mib 1024"
        " --uuid 5a1b7d1e-8a0b-4c51-9d1f-3a4f0a6c7d10",
        f"--disk /var/lib/tivisor/%i/disk.raw --read-only-disk {VMS}/seed.iso"
        " --nic debian,52:54:00:12:34:56",
        1024 + 16 + 256,
        "\nDeviceAllow=/dev/net/tun rw\n[Unit]\n"
        "Wants=sys-subsystem-net-devices-debian.device\n"
        "After=sys-subsystem-net-devices-debian.device\n",
    )
    disk = debian.directory / "disk.raw"
    must("dd", f"if={BLOCK}", f"of={disk}", "bs=1M", "conv=sparse", "status=none")
    must("dd", f"if={SOURCE}/partitions", f"of={disk}", "conv=notrunc", "status=none")
    debian.give(disk)
    for command in (
        "tuntap add debian mode tap user tivisor-debian vnet_hdr",
        "address add 10.0.0.1/24 dev debian",
        "link set debian up",
    ):
        must("ip", *command.split())

    kernel = f"--kernel {VMS}/vmlinuz --initramfs {VMS}/guest.cpio.gz"
    small.create(
        "--cpus 2 --memory-mib 1024",
        f"--disk /var/lib/tivisor/%i/disk.raw {kernel} --cmdline 'console=ttyS0 quiet guest=fill'",
        1024 + 16 + 256,
    )
    disk = small.directory / "disk.raw"
    must("truncate", "-s", "64M", str(disk))
    small.give(disk)

    say("== systemd-analyze")
    for unit in (debian.unit, debian.restore):
        result = run("systemd-analyze", "verify", unit)
        check(f"verify {unit}", not result.returncode and not result.stderr, result.stderr)
    say("     " + run("systemd-analyze", "security", debian.unit).stdout.strip().splitlines()[-1])


# What the settings forbid. The unit runs this instead of TiVisor.
PROBE = r"""
import ctypes, errno, os, socket, sys
def attempt(name, action):
    try:
        action()
        print(name, "possible", flush=True)
    except OSError as e:
        print(name, errno.errorcode.get(e.errno, e.errno), flush=True)
    except Exception as e:
        print(name, type(e).__name__, flush=True)
def in_child(name, action):
    child = os.fork()
    if child == 0:
        attempt(name, action)
        os._exit(0)
    status = os.waitpid(child, 0)[1]
    if os.WIFSIGNALED(status):
        print(name, "signal", os.WTERMSIG(status), flush=True)
libc = ctypes.CDLL(None, use_errno=True)
def call(name, *arguments):
    if getattr(libc, name)(*arguments) == -1:
        e = ctypes.get_errno()
        raise OSError(e, os.strerror(e))
def write(path):
    os.close(os.open(path, os.O_WRONLY | os.O_CREAT, 0o600))
status = open("/proc/self/status").read()
for line in status.splitlines():
    if line.split(":")[0] in ("Uid", "Gid", "Groups", "CapPrm", "CapBnd", "NoNewPrivs", "Seccomp"):
        print(line.replace("\t", " "))
attempt("open kvm", lambda: os.open("/dev/kvm", os.O_RDWR))
attempt("open tun", lambda: os.open("/dev/net/tun", os.O_RDWR))
attempt("open block", lambda: os.open("/dev/disk/by-id/virtio-guest-disk", os.O_RDONLY))
attempt("open rtc", lambda: os.open("/dev/rtc0", os.O_RDONLY))
attempt("open null", lambda: os.open("/dev/null", os.O_RDWR))
attempt("write disk", lambda: os.open("/var/lib/tivisor/probe/disk.raw", os.O_RDWR))
attempt("write directory", lambda: write("/var/lib/tivisor/probe/new"))
attempt("write runtime", lambda: write("/run/tivisor/probe/new"))
attempt("write shared", lambda: write("/var/shared/new"))
attempt("write tmp", lambda: write("/tmp/new"))
attempt("write var tmp", lambda: write("/var/tmp/new"))
attempt("write shm", lambda: write("/dev/shm/new"))
attempt("write sysctl", lambda: os.open("/proc/sys/kernel/randomize_va_space", os.O_WRONLY))
attempt("read other VM", lambda: os.listdir("/var/lib/tivisor/debian"))
attempt("read home", lambda: os.listdir("/home"))
attempt("see tmp", lambda: os.stat("/tmp/of-the-host"))
attempt("see process 1", lambda: os.stat("/proc/1"))
attempt("read meminfo", lambda: open("/proc/meminfo").read())
in_child("socket inet", lambda: socket.socket(socket.AF_INET))
in_child("socket unix", lambda: socket.socket(socket.AF_UNIX))
attempt("connect dbus", lambda: socket.socket(socket.AF_UNIX).connect("/run/dbus/system_bus_socket"))
in_child("namespace", lambda: call("unshare", 0x10000000))
in_child("mount", lambda: call("mount", b"none", b"/tmp", b"tmpfs", 0, None))
in_child("executable memory", lambda: __import__("mmap").mmap(-1, 4096, prot=7))
print("limits", __import__("resource").getrlimit(__import__("resource").RLIMIT_CORE), flush=True)
"""

EXPECTED = {
    "open kvm": "possible",
    "open tun": "EPERM",
    "open block": "EPERM",
    "open null": "possible",
    "write disk": "possible",
    "write directory": "EROFS",
    "write runtime": "possible",
    "write shared": "EROFS",
    "write tmp": "EACCES EROFS",
    "write var tmp": "EACCES EROFS",
    "write shm": "EACCES EROFS",
    "write sysctl": "EACCES EROFS",
    "read other VM": "EACCES",
    "read home": "EACCES",
    "see tmp": "EACCES ENOENT",
    "see process 1": "ENOENT",
    "read meminfo": "possible",
    "socket inet": "EAFNOSUPPORT",
    "socket unix": "possible",
    # Not wanted, but docs/systemd.md says so.
    "connect dbus": "possible",
    "namespace": "EPERM",
    "mount": "signal 31",
    "executable memory": "EPERM EACCES",
    "NoNewPrivs:": "1",
    "CapPrm:": "0000000000000000",
    "CapBnd:": "0000000000000000",
    "limits": "(0, 0)",
}


def restrictions():
    say("== what the settings forbid")
    probe.create("", "", 512)
    disk = probe.directory / "disk.raw"
    disk.touch()
    probe.give(disk)
    # Without the unit, the user can do all of this. So only the settings can forbid it.
    Path("/tmp/of-the-host").touch()
    os.makedirs("/var/shared", exist_ok=True)
    os.chmod("/var/shared", 0o777)
    os.chmod("/dev/net/tun", 0o666)
    os.chmod(BLOCK, 0o666)
    program = STATE / "probe.py"
    program.write_text(PROBE)
    os.chmod(STATE, 0o755)
    probe.add("probe.conf", f"[Service]\nExecStart=\nExecStart=/usr/bin/python3 {program}\n")

    def found():
        pairs = {}
        for line in probe.text().splitlines():
            for name in EXPECTED:
                if line.startswith(name + " "):
                    pairs[name] = line[len(name):].strip()
        return pairs

    outside = run("runuser", "-u", probe.user, "--", "python3", str(program)).stdout
    for name in ("open tun", "open block", "write directory", "write shared", "see tmp", "write shm",
                 "see process 1", "socket inet", "executable memory"):
        check(f"without the unit: {name}", f"{name} possible\n" in outside, outside)
    (probe.directory / "new").unlink(missing_ok=True)
    Path("/var/shared/new").unlink(missing_ok=True)

    result = start(probe.unit)
    check("the probe starts", result.returncode == 0, result.stderr, probe.why())
    wait_end(probe.unit)
    seen = found()
    for name, expected in EXPECTED.items():
        value = seen.get(name)
        good = value == expected or value in expected.split(" ")
        check(f"{name}: {expected}", good, f"found: {value}")
    say("     open rtc: " + re.search("open rtc (.*)", probe.text())[1])
    check("the probe ended normally", state(probe.unit) == "inactive", probe.why())
    os.chmod(BLOCK, 0o660)
    # As on Ubuntu and Debian, where everybody may open it.
    os.chmod("/dev/net/tun", 0o666)


def ping():
    return wait(lambda: run("ping", "-c1", "-W1", "10.0.0.2").returncode == 0, 60)


def normal():
    say("== start, reset and end")
    result = start(debian.unit)
    check("the VM starts", result.returncode == 0, result.stderr, debian.why())
    check("the guest runs", debian.runs_on(400), debian.text()[-1500:], debian.why())
    # This VM does not have the settings for large pages.
    warnings = [line for line in journal(debian.unit).splitlines()
                if "warning" in line and "2 MiB page" not in line]
    check("no warnings of TiVisor", not warnings, *warnings)
    status = debian.command("status")
    check("the user of the VM can use the socket", "running" in status.stdout,
          status.stdout, status.stderr)
    say("     " + " / ".join(line for line in status.stdout.splitlines() if "solation" in line))
    status = run(TIVISOR, "status", "--api", debian.api)
    check("root can use the socket", "running" in status.stdout, status.stderr)
    status = run("runuser", "-u", small.user, "--", TIVISOR, "status", "--api", debian.api)
    check("the user of another VM cannot", status.returncode == 1, status.stdout)
    mode = os.stat(os.path.dirname(debian.api)).st_mode & 0o7777
    check("the directory of the socket is private", mode == 0o700, oct(mode))
    check("the guest has the network", ping())
    say(f"     {used(debian, debian.unit)} MiB in addition to the RAM and the page cache, with a NIC")
    pid = show(debian.unit, "MainPID")
    tasks = f"/proc/{pid}/task"
    kinds = {
        tuple(re.search(f"{name}:\\s*(\\S+)", (Path(tasks) / task / "status").read_text())[1]
              for name in ("CapBnd", "NoNewPrivs", "Seccomp"))
        for task in os.listdir(tasks)
    }
    check("every thread is restricted", kinds == {("0" * 16, "1", "2")}, kinds)

    boots = len(debian.counts())
    reset = debian.command("reset")
    check("tivisor reset", reset.returncode == 0, reset.stderr)
    check("the guest runs after a reset", wait(lambda: len(debian.counts()) > boots, 400),
          debian.text()[-1000:])
    check("the same process", show(debian.unit, "MainPID") == pid)
    result = start(debian.restore)
    check("nothing to restore, and the VM runs: refused", result.returncode != 0)
    check("the VM still runs", debian.runs_on() and Path(debian.api).exists())
    result = run("systemctl", "restart", debian.unit)
    check("systemctl restart", result.returncode == 0, result.stderr, debian.why())
    check("the guest runs after it", wait(lambda: len(debian.counts()) > boots + 1, 400),
          debian.text()[-1000:])

    begin = time.monotonic()
    must("systemctl", "stop", debian.unit)
    check("systemctl stop turns the guest off", debian.end() == GOOD, debian.end(), debian.why(),
          debian.text()[-2000:])
    say(f"     after {time.monotonic() - begin:.0f} s")
    check("the socket has gone", not Path(debian.api).parent.exists())

    say("== a guest that needs 100 seconds to turn its power off")
    text = (debian.settings / "vm.conf").read_text()
    debian.add("vm.conf", text.replace("TIVISOR_BOTH=", "TIVISOR_BOTH=--shutdown-timeout 180 "))
    boots = len(debian.counts())
    must("systemctl", "start", debian.unit)
    check("the guest runs", wait(lambda: len(debian.counts()) > boots, 400) and ping(),
          debian.text()[-1000:], debian.why())
    must("ip", "address", "add", "10.0.0.9/24", "dev", "debian")
    begin = time.monotonic()
    must("systemctl", "stop", debian.unit)
    seconds = time.monotonic() - begin
    check("--shutdown-timeout 180 gives it the time", debian.end() == GOOD and seconds > 95,
          seconds, debian.end(), debian.why(), debian.text()[-2000:])
    say(f"     after {seconds:.0f} s")
    must("ip", "address", "delete", "10.0.0.9/24", "dev", "debian")
    debian.add("vm.conf", text)

    say("== a guest that does not react to the power button")
    must("systemctl", "start", small.unit)
    check("the guest runs", wait(lambda: "GUEST filled" in small.text(), 200), small.text()[-800:],
          small.why())
    begin = time.monotonic()
    must("systemctl", "stop", small.unit)
    seconds = time.monotonic() - begin
    check("143 is no failure", small.end() == "success exited 143, no failure" and seconds < 80,
          small.end(), small.why())
    say(f"     after {seconds:.0f} s")

    say("== a VM without settings")
    (small.settings / "vm.conf").rename(STATE / "vm.conf")
    must("systemctl", "daemon-reload")
    check("no start", start(small.unit).returncode != 0 and small.end() == "success exited 143, no failure",
          small.why())
    (STATE / "vm.conf").rename(small.settings / "vm.conf")
    must("systemctl", "daemon-reload")

    say("== a killed VM")
    must("systemctl", "start", small.unit)
    must("systemctl", "kill", "--signal=KILL", small.unit)
    wait_end(small.unit)
    check("it is a failure", state(small.unit) == "failed", state(small.unit))
    check("nothing starts it again", stays(small.unit, "failed"))
    check("systemd removed the socket", not Path(small.api).parent.exists())
    check("it starts again on request", start(small.unit).returncode == 0, small.why())
    must("systemctl", "stop", small.unit)


def limits():
    say("== limits")
    small.log.write_text("")
    must("systemctl", "start", small.unit)
    check("the guest uses its RAM", wait(lambda: "GUEST filled" in small.text(), 200), small.why())
    for number in range(5):
        result = small.save()
        if not check(f"save {number + 1} of 5 with all of the RAM in use", result.returncode == 0,
                     result.stderr, small.why()):
            break
        # The VM runs on, so what was saved does not fit any more.
        check("resume", small.command("resume").returncode == 0)
        shutil.rmtree(small.directory / "saved")
    events = (small.group() / "memory.events").read_text().replace("\n", ", ")
    say(f"     peak {small.number('memory.peak') // MIB} MiB of "
        f"{small.number('memory.max') // MIB} MiB, {events}")
    say(f"     {used(small, small.unit)} MiB in addition to the RAM and the page cache")
    say(f"     threads: {small.number('pids.peak')} of {small.number('pids.max')}")
    must("systemctl", "stop", small.unit)

    small.add("zz-limit.conf", "[Service]\nMemoryMax=600M\nMemorySwapMax=0\n")
    must("systemctl", "start", small.unit)
    wait_end(small.unit, 200)
    values = show(small.unit, "ActiveState", "Result")
    check("MemoryMax= ends a VM that needs more", values == {
        "ActiveState": "failed", "Result": "oom-kill"}, values, small.why())
    check("nothing starts it again", state(small.unit) == "failed")
    small.remove("zz-limit.conf")

    settings = small.settings / "vm.conf"
    text = settings.read_text()
    small.add("vm.conf", text.replace("guest=fill", "guest=busy"))
    for quota in (200, 50):
        small.add("zz-limit.conf", f"[Service]\nCPUQuota={quota}%\n")
        small.log.write_text("")
        must("systemctl", "start", small.unit)
        wait(lambda: "GUEST busy" in small.text(), 300)

        def usage():
            line = (small.group() / "cpu.stat").read_text().split()
            return int(line[1]) / 1e6

        # This measures how much it uses in this time.
        before, begin = usage(), time.monotonic()
        time.sleep(10)
        percent = 100 * (usage() - before) / (time.monotonic() - begin)
        check(f"CPUQuota={quota}%", 0.75 * quota < percent < 1.1 * quota, percent)
        say(f"     {percent:.0f}% of one CPU, with 2 vCPUs that are always busy")
        must("systemctl", "stop", small.unit)
    small.remove("zz-limit.conf")
    small.add("vm.conf", text)

    small.add("zz-limit.conf", "[Service]\nTasksMax=10\n")
    start(small.unit)
    wait_end(small.unit)
    check("TasksMax= that is too small: no start", state(small.unit) == "failed", small.why())
    small.remove("zz-limit.conf")
    run("systemctl", "reset-failed")


def save_and_leave():
    say("== save, and restart the host")
    must("systemctl", "enable", debian.unit)
    must("systemctl", "start", debian.unit)
    check("the guest runs", debian.runs_on(400), debian.why())
    result = debian.save("--terminate")
    check("tivisor save --terminate", result.returncode == 0, result.stderr, debian.why())
    wait_end(debian.unit)
    check("the VM has ended normally", debian.end() == GOOD, debian.end(), debian.why())
    check("nothing starts it again", stays(debian.unit, "inactive"))
    result = start(debian.unit)
    check("a normal start is refused", result.returncode != 0 and state(debian.unit) == "inactive")
    say("     " + result.stderr.strip().replace("\n", " / "))
    say("     " + journal(debian.unit).strip().splitlines()[-1])
    (STATE / "boot").write_text(list(debian.counts())[-1])
    (STATE / "size").write_text(str(len(debian.text())))
    (STATE / "disk").write_text(str(os.stat(debian.directory / "disk.raw").st_mtime_ns))


def still_saved(what):
    """The host has restarted. The VM is saved, and nothing has started it or changed its disk."""
    say(f"== the host has restarted, {what}")
    must("ip", "tuntap", "add", "debian", "mode", "tap", "user", "tivisor-debian", "vnet_hdr")
    must("ip", "address", "add", "10.0.0.1/24", "dev", "debian")
    must("ip", "link", "set", "debian", "up")
    # systemd decides about all enabled services before this one, which comes after multi-user.target.
    check("the enabled VM has not started", stays(debian.unit, "inactive"), debian.why())
    check("its guest did nothing", len(debian.text()) == int((STATE / "size").read_text()))
    check("its disk is as before", os.stat(debian.directory / "disk.raw").st_mtime_ns == int(
        (STATE / "disk").read_text()))
    # Otherwise the unit was perhaps not enabled.
    text = run("journalctl", "-b", "-u", debian.unit, "-o", "cat").stdout
    check("because it was refused", "Assertion failed for tivisor@debian.service" in text, text)


def commands(text=None):
    """The blocks of commands in docs/systemd.md, or in a part of it."""
    text = text or (SOURCE / "systemd.md").read_text()
    return [textwrap.dedent(block) for _, block in
            re.findall(r"(?ms)^( *)```sh\n(.*?)^\1```", text)]


# The words with which documented() finds the commands for each task.
SETUP = "tivisor-vm create vm1 disk.raw\n"
REMOVE = "tivisor-vm remove"
SAVE = "tivisor-vm save"
OWNERSHIP = "sudo -u tivisor-vm1 tivisor ownership create"
IS_UNCHANGED = "-newer"
OLD_RECORD = "/old-ownership"
COPY = "mkdir -m 700 /var/lib/tivisor/copies-vm1.part"
USE_COPY = "--remove-destination"
# Two messages that docs/systemd.md asks for.
SAVED = "is saved, and its service has ended"
DISKS_FIT = "The disks still fit to the saved data with the ID"
CONTINUE = "tivisor-vm continue"
NO_RECORD = "no ownership record protects the VM"
FROM_DISK = "tivisor-vm start-from-disk"
RETRY = "--retry-disks"
UDEV = "udevadm trigger"
KEEP_OLD = "sudo mkdir -m 755 $old.part $old.part/bin"
LEFT = "systemctl show -P ControlGroup"
LEAVE = "sudo systemctl disable tivisor@vm1"
OLD_BACK = "sudo install -m 755 $old/bin/"

# The blocks that documented() has returned.
used_blocks = STATE / "used"


def documented(words):
    """The only block of commands with these words."""
    found = [block for block in commands() if words in block]
    assert len(found) == 1, (words, found)
    with open(used_blocks, "a") as file:
        file.write(words + "\n")
    return found[0]


class Shell:
    """An interactive shell. It gets the commands of docs/systemd.md as if somebody pasted them, so it
    goes on after an error."""

    def __init__(self, directory="/", user=ADMIN):
        # Without editing, it does not repeat the commands in its output.
        self.process = subprocess.Popen(
            ["runuser", "-u", user, "--", "bash", "--norc", "--noprofile", "--noediting", "-i"],
            cwd=directory, text=True,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        self.run("PS1= PS2=")

    def run(self, block):
        """The exit code of the last command, and the output of all."""
        self.process.stdin.write(f'{block}\necho "END OF"" BLOCK $?"\n')
        self.process.stdin.flush()
        lines = []
        for line in self.process.stdout:
            if found := re.search(r"END OF BLOCK (\d+)$", line):
                lines.append(line[:found.start()])
                return int(found[1]), "".join(lines)
            lines.append(line)
        raise RuntimeError(f"the shell has ended: {lines}")


def for_vm(name, words):
    """The documented commands, with the name of another VM."""
    return documented(words).replace("vm1", name).replace("NAME", name)


def follow(vm, words, change=lambda block: block):
    """Runs the documented commands for a VM."""
    return Shell(HOME).run(change(for_vm(vm.name, words)))


def resume(vm):
    """The documented command, which is not in a block."""
    [command] = re.findall(r"`(sudo tivisor-vm resume [^`]*)`", (SOURCE / "systemd.md").read_text())
    return Shell(HOME).run(command.replace("vm1", vm.name))


def begin(vm, words):
    """Begins the documented command in a process group of its own."""
    return subprocess.Popen(["bash", "-c", "exec " + for_vm(vm.name, words).replace("sudo ", "")],
                            text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                            start_new_session=True)


def interrupted(vm, words, condition):
    """Runs the documented command, with Ctrl-C as soon as the condition is true for its process."""
    process = begin(vm, words)
    is_true = wait(lambda: condition(process))
    was_there = process.poll() is None
    os.killpg(process.pid, signal.SIGINT)
    text = process.communicate(timeout=300)[0]
    check(f"the command was interrupted in time: {words}", is_true and was_there, text)
    return process.returncode, text


def command_of(unit):
    """The name of the program that a service runs before or after its main one."""
    try:
        return Path(f"/proc/{show(unit, 'ControlPID')}/comm").read_text().strip()
    except OSError:
        return ""


def is_waiting(process):
    """Whether this tivisor-vm sleeps before it looks at the service again."""
    try:
        children = Path(f"/proc/{process.pid}/task/{process.pid}/children").read_text().split()
        return any(Path(f"/proc/{child}/comm").read_text() == "sleep\n" for child in children)
    except OSError:
        return False


def is_locked(path):
    """Does not take the lock: the program that the test waits for would be refused just then."""
    number = os.stat(path).st_ino
    locks = [line.split() for line in Path("/proc/locks").read_text().splitlines()]
    return any(lock[1] == "FLOCK" and lock[5].endswith(f":{number}") for lock in locks)


def places(vm):
    """The directories with saved data. The old ones have the time instead of a fixed name."""
    return sorted(re.sub(r"\d+-\d+", "TIME", path.name) for path in vm.directory.iterdir() if path.is_dir())


def delete_old(vm):
    """The commands never delete saved data, and the disk of this machine is small."""
    for path in vm.directory.glob("old-*"):
        shutil.rmtree(path)
    must("fstrim", "/")


def set_up_admin():
    must("useradd", "--create-home", "--shell", "/bin/bash", ADMIN)
    rules = Path("/etc/sudoers.d/admin")
    rules.write_text(f"{ADMIN} ALL=(ALL:ALL) NOPASSWD: ALL\n")
    rules.chmod(0o440)
    for source, target in (("tivisor", "target/release"), ("OVMF.fd", ".tmp/firmware"),
                           *((unit, "examples/systemd") for unit in UNIT_FILES),
                           ("tivisor-vm", "examples/systemd"),
                           ("vm.conf", "examples/systemd")):
        (HOME / target).mkdir(parents=True, exist_ok=True)
        shutil.copy(SOURCE / source, HOME / target)
    must("chown", "-R", f"{ADMIN}:{ADMIN}", str(HOME.parent))


def not_restored(what, reason=""):
    """The guest has not run, and the documented commands say so. The data stays complete, nothing else
    can use it, and the same commands can try it again."""
    code, text = follow(debian, CONTINUE)
    check(f"{what}: the commands say that the guest has not run", code == 1 and reason in text
          and "the guest has not run" in text and "saved is as before" in text, text, debian.why())
    check(f"{what}: it is complete and has its first name", places(debian) == ["saved"]
          and sorted(os.listdir(debian.directory / "saved")) == ["ram", "state"], places(debian))
    check(f"{what}: no start", start(debian.unit).returncode != 0)


def restore_fails():
    still_saved("while the VM was saved")
    other_machine_id()
    say("== a restore that fails before the guest runs")
    saved, restored = debian.directory / "saved", debian.directory / "restored"
    settings = debian.settings / "vm.conf"
    text = settings.read_text()
    debian.add("vm.conf", text.replace(f"--read-only-disk {VMS}/seed.iso", ""))
    # The commands also accept a failure of a start that they did not begin or did not see.
    start(debian.restore)
    check("a restore without the commands has failed", wait_end(debian.restore)
          and state(debian.restore) == "failed" and places(debian) == ["restored"], places(debian))
    check("no other restore", start(debian.restore).returncode != 0)
    # systemd refuses the sixth start within 10 seconds, if the unit does not forbid that.
    for number in range(8):
        not_restored(f"exit code 1, attempt {number + 1}", "status=1/FAILURE")
    check("the wrong disks: exit code 1", debian.end() == "exit-code exited 1, failed", debian.end())
    debian.add("vm.conf", text.replace("--disk ", "--dsk "))
    # As after a restart of the host.
    must("systemctl", "reset-failed", debian.restore)
    not_restored("exit code 2", "status=2/INVALIDARGUMENT")
    os.chmod(TIVISOR, 0o644)
    not_restored("exit code 203", "Failed to start tivisor-restore@debian.service")
    os.chmod(TIVISOR, 0o755)
    debian.add("vm.conf", text)
    debian.add("zz-user.conf", "[Service]\nUser=nobody-has-this-name\n")
    not_restored("no such user")
    debian.remove("zz-user.conf")
    debian.add("zz-sync.conf", "[Service]\nExecStartPre=\nExecStartPre=+/usr/bin/mv -T "
               f"{saved} {restored}\nExecStartPre=+/bin/false\n")
    not_restored("the names cannot be stored")
    debian.remove("zz-sync.conf")

    ownership_begins()

    say("== the host crashes between the new name and the start of TiVisor")
    debian.add("zz-wait.conf", "[Service]\nTimeoutStartSec=infinity\nExecStartPre=/bin/sleep infinity\n")
    # From here on, only the service itself writes the names to the disk.
    os.sync()
    must("systemctl", "start", "--no-block", debian.restore)
    check("the saved VM has its second name", wait(restored.exists))
    check("it has stored this name, and goes on", wait(lambda: command_of(debian.restore) == "sleep"),
          command_of(debian.restore), debian.why())
    # The results of the tests, but not the names.
    for path in STATE.iterdir():
        with open(path) as file:
            os.fsync(file)
    Path("/proc/sysrq-trigger").write_text("b")
    # The crash ends this. Only without one, the test goes on.
    time.sleep(300)
    check("the host crashed", False)


def record(unit):
    """What the service has said since its last start."""
    return run("journalctl", "-o", "cat", "--no-pager",
               f"_SYSTEMD_INVOCATION_ID={show(unit, 'InvocationID')}").stdout


UNCLEAN = "was not stopped properly"
NEW_ID = "the VM gets a new VM Generation ID"


def use_record(vm, is_used):
    """Removes or writes the # before the two lines of vm.conf, as docs/systemd.md says."""
    path = vm.settings / "vm.conf"
    old, new = ("#", "") if is_used else ("", "#")
    text, count = re.subn(rf'(?m)^{old}(Environment="TIVISOR_OWNERSHIP=|ReadWritePaths=.*/ownership$)',
                          rf"{new}\1", path.read_text())
    assert count == 2, text
    path.write_text(text)
    must("systemctl", "daemon-reload")


def ownership_begins():
    say("== an ownership record")
    code, text = follow(small, OWNERSHIP)
    check("the documented command", code == 0 and (small.directory / "ownership").is_dir(), text)
    use_record(small, True)
    must("systemctl", "start", small.unit)
    check("the VM starts", wait(lambda: "running" in small.command("status").stdout, 60), small.why())
    check("without a warning", UNCLEAN not in record(small.unit) and NEW_ID not in record(small.unit),
          record(small.unit))
    # The host crashes now, see the caller.


def ownership():
    say("== an ownership record, after a crash of the host")
    once = Path("/run/tivisor-vm/small.from-disk")

    def runs(unit):
        return wait(lambda: re.search(r"(?m)^State: +running$", small.command("status").stdout), 60) \
            and state(unit) == "active"

    must("systemctl", "start", small.unit)
    check("a normal start, with a warning", runs(small.unit) and UNCLEAN in record(small.unit),
          small.why())
    code, text = follow(small, SAVE)
    check("save", code == 0, text, small.why())
    copy = small.directory / "copy"
    must("cp", "-a", str(small.directory / "saved"), str(copy))
    code, text = follow(small, CONTINUE)
    check("continue", code == 0 and runs(small.restore), text, small.why())
    code, text = follow(small, "sudo systemctl stop tivisor@vm1")
    check("stop", code == 0 and wait_end(small.restore), text)
    # Only the record can notice this.
    copy.rename(small.directory / "saved")
    code, text = follow(small, CONTINUE)
    check("the same data are refused a second time", code == 1 and "has not run" in text
          and "do not have the last state" in text and places(small).count("saved") == 1, text)

    code, text = follow(small, FROM_DISK)
    check("a start from the disk", code == 0 and runs(small.unit) and not once.exists(), text, small.why())
    check("which gives the saved VM up", NEW_ID in record(small.unit), record(small.unit))
    code, text = follow(small, SAVE)
    check("save", code == 0, text, small.why())
    # As if its file system was not mounted.
    found = small.directory / "ownership/record"
    away = small.directory / "record-of-the-test"
    found.rename(away)
    code, text = follow(small, CONTINUE)
    check("without the record, the saved VM does not continue", code == 1 and "has not run" in text
          and "first check whether its file system is mounted" in text and "saved" in places(small), text)
    code, text = follow(small, FROM_DISK)
    check("and is not given up", code == 1 and "there is no ownership record in" in text
          and "saved" in places(small) and not once.exists(), text)
    away.rename(found)
    # As if the command was killed after this.
    (small.directory / "saved").rename(small.directory / "old-20260101-000000-saved")
    start(small.unit)
    wait_end(small.unit)
    check("a normal start does not give it up", state(small.unit) == "failed"
          and "rolled-back" in record(small.unit), record(small.unit))
    small.add("zz-restart.conf", "[Service]\nRestart=on-failure\n")
    code, text = follow(small, FROM_DISK)
    check("the same command does", code == 0 and runs(small.unit) and not once.exists()
          and NEW_ID in record(small.unit), text, small.why())
    before = show(small.unit, "InvocationID")
    # As if the command was killed before it could delete this.
    once.write_text(f"TIVISOR_OWNERSHIP=--ownership {small.directory}/ownership"
                    " --ownership-claim rolled-back\n")
    must("systemctl", "kill", "--signal=KILL", small.unit)
    check("a restart by systemd after it", wait(
        lambda: show(small.unit, "InvocationID") != before, 30) and runs(small.unit), small.why())
    check("does not claim it again, and warns", NEW_ID not in record(small.unit)
          and UNCLEAN in record(small.unit), record(small.unit))
    small.remove("zz-restart.conf")
    must("systemctl", "kill", "--signal=KILL", small.unit)
    wait_end(small.unit)
    code, text = follow(small, FROM_DISK)
    check("a start from the disk after a crash also warns", code == 0 and runs(small.unit)
          and UNCLEAN in record(small.unit), text, record(small.unit))
    must("systemctl", "stop", small.unit)
    must("systemctl", "start", small.unit)
    check("a normal start after it", runs(small.unit) and UNCLEAN not in record(small.unit)
          and NEW_ID not in record(small.unit), record(small.unit))
    must("systemctl", "stop", small.unit)
    delete_old(small)
    refused_by_record()
    use_record(small, False)
    shutil.rmtree(small.directory / "ownership")
    delete_old(small)


def is_running(vm, unit):
    return wait(lambda: re.search(r"(?m)^State: +running$", vm.command("status").stdout), 60) \
        and state(unit) == "active"


def continue_without_record(vm, what, reason):
    """The record refuses the saved VM, which fits to its disk. This is the way in docs/systemd.md."""
    page = (SOURCE / "systemd.md").read_text()
    code, text = follow(vm, CONTINUE)
    check(f"{what}: refused, with the documented reason and the way to the page",
          code == 1 and reason in text and f"`{reason}`" in page
          and '"If the record refuses a saved VM"' in text
          and "### If the record refuses a saved VM\n" in page
          and places(vm) == ["ownership", "saved"], text)
    check(f"{what}: before the command that gives it up",
          text.index("If the record refuses") < text.index("tivisor-vm start-from-disk"), text)
    disk = vm.directory / "disk.raw"
    # Only one of the callers has added this one.
    disks = [disk] + [path for path in [vm.directory / "data.raw"] if path.exists()]
    copies = VMS / f"copies-{vm.name}"

    def are_same():
        return all(filecmp.cmp(path, copies / path.name, shallow=False) for path in disks)

    def copy_all(block):
        """Adds the other disks before the last path, as the page says."""
        found = f" {copies}.part/ &&"
        assert block.count(found) == 1, block
        return block.replace(found, "".join(f" {path}" for path in disks[1:]) + found)

    seen = follow(vm, COPY, copy_all)[1]
    # As if the file system was full.
    code, text = follow(vm, COPY, lambda block: f"(ulimit -f 100\n{copy_all(block)})")
    part = Path(f"{copies}.part")
    check(f"{what}: copies that fail do not get the name of complete ones", code != 0
          and not filecmp.cmp(disk, part / disk.name, shallow=False) and are_same(), text)
    code, text = follow(vm, COPY, copy_all)
    check(f"{what}: and nothing uses them", code != 0 and part.exists() and are_same(), text)
    shutil.rmtree(part)
    # The user of the VM can replace a disk by a link to a file that only root can read.
    for path in disks:
        aside, secret = path.with_name("aside"), Path("/root/secret")
        secret.write_text("a secret")
        path.rename(aside)
        path.symlink_to(secret)
        code, text = follow(vm, COPY, copy_all)
        check(f"{what}: a link instead of {path.name} is shown and not followed", code != 0
              and f"-> {secret}" in text and part.exists() and (part / path.name).is_symlink(), text)
        shutil.rmtree(part)
        aside.replace(path)
        secret.unlink()
    check(f"{what}: and the copies are as before", are_same())
    seen += follow(vm, COPY, copy_all)[1]
    older = Path(f"{copies}.~1~")
    check(f"{what}: the copies of all disks are complete", seen == "" and not part.exists()
          and are_same() and all(filecmp.cmp(path, older / path.name, shallow=False) for path in disks), seen)
    shutil.rmtree(older)
    check(f"{what}: only root can open them", all(
        run("runuser", "-u", user, "--", "cat", str(copies / path.name)).returncode != 0
        for path in disks for user in (ADMIN, f"tivisor-{vm.name}")))
    find = for_vm(vm.name, IS_UNCHANGED).splitlines()[0]
    code, text = Shell(HOME).run(find)
    check(f"{what}: the disk is not newer", code == 0 and not text.strip(), text)
    # The same content, but another program has written it.
    before = os.stat(disk)
    must("dd", f"if={disk}", f"of={disk}", "bs=4096", "count=1", "conv=notrunc", "status=none")
    code, changed = Shell(HOME).run(find)
    check(f"{what}: a changed disk would be shown", code == 0 and changed == f"{disk}\n", changed)
    target = disk.with_name("target.raw")
    disk.rename(target)
    disk.symlink_to(target)
    code, changed = Shell(HOME).run(find)
    check(f"{what}: also through a link", code == 0 and changed == f"{disk}\n", changed)
    target.replace(disk)
    os.utime(disk, ns=(before.st_atime_ns, before.st_mtime_ns))

    use_record(vm, False)
    code, seen = follow(vm, OLD_RECORD)
    check(f"{what}: the old record is put aside", code == 0
          and places(vm) == ["old-ownership", "saved"], seen, places(vm))
    code, seen = follow(vm, CONTINUE)
    check(f"{what}: it continues without the record", code == 0 and is_running(vm, vm.restore), seen,
          vm.why())
    status = run("tivisor-vm", "status", vm.name)
    check(f"{what}: with a reminder", NO_RECORD in seen and NO_RECORD in status.stderr
          and NO_RECORD not in status.stdout, seen, status.stderr)
    check(f"{what}: from the saved data", "restored the saved VM" in record(vm.restore),
          record(vm.restore))
    code, seen = follow(vm, "sudo systemctl stop tivisor@vm1")
    check(f"{what}: it is stopped", code == 0 and wait_end(vm.restore), seen)
    # The way back, if the guest had found errors in its file systems.
    for path in disks:
        must("dd", "if=/dev/urandom", f"of={path}", "bs=4096", "count=1", "conv=notrunc", "status=none")
    old = {path: path.stat() for path in disks}
    before = {path.name: (copies / path.name).read_bytes() for path in disks}

    def replace(path, change=lambda block: block):
        return follow(vm, USE_COPY, lambda block: change(block.replace("disk.raw", path.name)))

    if disks[1:]:
        code, seen = replace(disk)
        check(f"{what}: the first disk is replaced", code == 0 and not are_same()
              and filecmp.cmp(disk, copies / disk.name, shallow=False), seen)
        code, seen = replace(disks[1], lambda block: f"(ulimit -f 100\n{block})")
        check(f"{what}: the second one is not, after an interruption", code != 0
              and disks[1].stat().st_ino == old[disks[1]].st_ino, seen)
        # What a restart of the host would do.
        must("systemctl", "start", vm.unit)
        check(f"{what}: the VM starts with both", is_running(vm, vm.unit), vm.why())
        code, seen = follow(vm, "sudo systemctl stop tivisor@vm1")
        check(f"{what}: it is stopped again", code == 0 and wait_end(vm.unit), seen)
        must("dd", "if=/dev/urandom", f"of={disk}", "bs=4096", "count=1", "conv=notrunc", "status=none")
    # The user of the VM owns the directory, so root must not follow a link there.
    trap = Path("/var/trap")
    trap.mkdir()
    disk.with_name("disk.raw.part").symlink_to(trap)
    results = [replace(path) for path in disks]
    check(f"{what}: nothing follows a link", trap.stat().st_uid == 0 and not list(trap.iterdir()))
    trap.rmdir()
    check(f"{what}: the copies replace all disks", all(code == 0 for code, _ in results)
          and are_same() and all((new.st_uid, new.st_gid, new.st_mode)
                                 == (old[path].st_uid, old[path].st_gid, old[path].st_mode)
                                 for path in disks for new in [path.stat()]), results)
    check(f"{what}: the disks from before are kept", all(
        path.with_name(path.name + ".~1~").stat().st_ino == old[path].st_ino for path in disks)
          and not list(vm.directory.glob("*.part")))
    check(f"{what}: and so are the copies", before
          == {path.name: path.read_bytes() for path in copies.iterdir()})
    for path in vm.directory.glob("*.raw.~*~"):
        path.unlink()
    code, seen = follow(vm, FROM_DISK)
    check(f"{what}: the copy of the disk starts, with a reminder", code == 0
          and is_running(vm, vm.unit) and NO_RECORD in seen, seen, vm.why())
    must("systemctl", "stop", vm.unit)
    shutil.rmtree(copies)

    code, seen = follow(vm, OWNERSHIP)
    use_record(vm, True)
    must("systemctl", "start", vm.unit)
    said = record(vm.unit)
    check(f"{what}: the VM starts with a new record, without a warning", code == 0
          and is_running(vm, vm.unit) and UNCLEAN not in said and NEW_ID not in said, seen, vm.why())
    check(f"{what}: without a reminder", NO_RECORD not in run("tivisor-vm", "status", vm.name).stderr)
    # Now that the new one is used.
    delete_old(vm)


def refused_by_record():
    say("== a record that could not be written refuses a saved VM which still fits to its disks")
    # A second disk, which everybody could read outside the directory of the VM.
    settings = (small.settings / "vm.conf").read_text()
    data = small.directory / "data.raw"
    must("dd", "if=/dev/urandom", f"of={data}", "bs=1M", "count=8", "status=none")
    small.give(data)
    data.chmod(0o644)
    text = settings.replace("/%i/disk.raw ", "/%i/disk.raw --disk /var/lib/tivisor/%i/data.raw ")
    assert text.count("data.raw") == 1, text
    small.add("vm.conf", text + f"\n[Service]\nReadWritePaths={data}\n")
    must("systemctl", "start", small.unit)
    check("the VM starts", is_running(small, small.unit), small.why())
    # Somebody holds the lock for changes longer than TiVisor waits at its end.
    with subprocess.Popen(["flock", str(small.directory / "ownership/lock"), "sleep", "1000"],
                          start_new_session=True) as blocker:
        wait(lambda: is_locked(small.directory / "ownership/lock"), 5)
        code, text = follow(small, SAVE)
        os.killpg(blocker.pid, signal.SIGKILL)
    check("the save has succeeded, with the documented message", code == 0
          and SAVED in text and places(small) == ["ownership", "saved"], text)
    text = follow(small, IS_UNCHANGED)[1]
    check("the journal tells that the disks still fit", DISKS_FIT in text
          and f"`{DISKS_FIT}`" in (SOURCE / "systemd.md").read_text(), text)
    refused = follow(small, CONTINUE)[1]
    of_save = re.findall(f"{DISKS_FIT} ([0-9a-f-]+)", text)
    of_continue = re.findall(r"has the ID ([0-9a-f-]+)", refused)
    check("with one warning", text.count("warning: --ownership") == 1, text)
    check("with the ID that `continue` shows", of_save and set(of_save) == set(of_continue), text, refused)
    continue_without_record(small, "not written", "the VM was not stopped properly after its last start")

    # For a user who is not sure: a new record, and a start from the disk.
    code, text = follow(small, SAVE)
    check("it is saved again", code == 0, text)
    follow(small, OLD_RECORD)
    code, text = follow(small, OWNERSHIP)
    check("a new record for a saved VM", code == 0, text)
    code, text = follow(small, CONTINUE)
    check("does not know it", code == 1 and "do not have the last state" in text, text)
    code, text = follow(small, FROM_DISK)
    check("but can give it up", code == 0 and is_running(small, small.unit), text, small.why())
    must("systemctl", "stop", small.unit)
    small.add("vm.conf", settings)
    data.unlink()


def new_machine_id():
    say("== a saved VM with a record, and the host gets another machine ID")
    code, text = follow(small, OWNERSHIP)
    use_record(small, True)
    small.record("StandardOutput=journal\nLogNamespace=tivisor-%i")
    must("systemctl", "start", small.unit)
    check("the VM starts", code == 0 and is_running(small, small.unit), text, small.why())
    check("the guest is in the journal of the VM", wait(lambda: "GUEST" in run(
        "journalctl", "--namespace=tivisor-small", "-o", "cat", "--no-pager").stdout, 60))
    code, text = follow(small, SAVE)
    check("it is saved, with the documented message", code == 0 and SAVED in text, text)
    # At the very end: `journalctl` shows nothing from before without --merge as soon as this has changed,
    # but systemd only uses it after the restart.
    Path("/etc/machine-id").write_text("0123456789abcdef0123456789abcdef\n")


def other_machine_id():
    say("== the host has another machine ID since the restart")
    check("systemd uses it", must("systemd-id128", "machine-id").startswith("0123456789abcdef"))
    text = follow(small, IS_UNCHANGED)[1]
    # Nothing says this but the service that has saved the VM, before the restart.
    ended = f"{small.unit}: Deactivated successfully"
    check("the documented command shows the journal from before", ended in text, text)
    check("without a message about the record", "warning: --ownership" not in text
          and DISKS_FIT not in text, text)
    [command] = [line for line in for_vm(small.name, IS_UNCHANGED).splitlines() if "journalctl" in line]
    check("which needs --merge", ended not in Shell(HOME).run(command.replace(" --merge", ""))[1])
    [command] = re.findall(r"`(sudo journalctl [^`]*--merge --namespace=tivisor-vm1)`",
                           (SOURCE / "systemd.md").read_text())
    code, text = Shell(HOME).run(command.replace("vm1", small.name))
    check("the documented command for a journal of its own also shows what was before",
          code == 0 and "GUEST" in text, text)
    text = Shell(HOME).run("sudo journalctl --no-pager --merge --namespace=+tivisor-small")[1]
    check("and so does the command that shows both journals", "GUEST" in text and ended in text, text[-2000:])
    small.record(f"StandardOutput=append:{small.log}")
    continue_without_record(small, "another machine ID",
                            "the ownership record says that the VM belongs to another host. It also says this if the "
                            "machine ID of this host has changed")
    must("systemctl", "stop", small.unit)
    use_record(small, False)
    shutil.rmtree(small.directory / "ownership")


def no_space():
    say("== the host has no space for a disk")
    place, other = Path("/mnt/small"), Path("/mnt/small/other")
    place.mkdir()
    must("truncate", "-s", "120M", "/var/small.img")
    must("mkfs.ext4", "-q", "/var/small.img")
    must("mount", "-o", "loop", "/var/small.img", str(place))
    must("dd", "if=/dev/zero", f"of={other}", "bs=1M", "count=70", "status=none")
    disk = place / "disk.raw"
    must("truncate", "-s", "64M", str(disk))
    small.give(disk)
    before = (small.settings / "vm.conf").read_text()
    text = before.replace("guest=fill", "guest=write").replace(
        "TIVISOR_BOTH=--disk /var/lib/tivisor/%i/disk.raw",
        f"TIVISOR_BOTH=--disk /var/lib/tivisor/%i/disk.raw --disk {disk} --write-errors pause")
    assert text.count("guest=write") == 1 and text.count("--write-errors pause") == 1, text
    small.add("vm.conf", text + f"\n[Service]\nReadWritePaths={disk}\n")

    def waits():
        text = run(SCRIPT, "status", "small").stdout
        return "State:          paused\n" in text and re.search("(?m)^Paused by: +disk_error$", text)

    small.log.write_text("")
    must("systemctl", "start", small.unit)
    check("the VM waits, and the status shows it as documented", wait(waits, 60),
          run(SCRIPT, "status", "small"), small.why())
    text = run(SCRIPT, "status", "small").stdout
    check("the status also shows the disk and why", re.search(
        r"(?m)^Device: +disks/disk1 .*waiting, cannot write to the disk: No space left", text), text)
    documented_command = for_vm("small", RETRY).strip()
    code, text = follow(small, FROM_DISK)
    check("start-from-disk tells the documented command", code == 0
          and text.endswith(f"{documented_command}\n"), text)
    code, text = resume(small)
    check("resume without the option changes nothing", code == 1 and waits(), code, text)
    code, text = follow(small, SAVE)
    check("no save", code == 1 and waits() and places(small) == [], text, places(small))
    code, text = follow(small, RETRY)
    check("no success without space: exit code 3", code == 3 and wait(waits, 5), code, text)
    check("the guest has not noticed anything", "GUEST" in small.text() and "error" not in small.text(),
          small.text())
    other.unlink()
    code, text = follow(small, RETRY)
    check("with space", code == 0, code, text)
    check("the guest has written everything", wait(lambda: "GUEST written" in small.text(), 60)
          and "error" not in small.text(), small.text(), small.why())
    check("and it is on the disk", disk.read_bytes()[:48 * MIB] == b"x" * (48 * MIB))
    code, text = follow(small, SAVE)
    check("it can be saved now", code == 0, text)
    code, text = follow(small, CONTINUE)
    check("and continues with the same setting", code == 0 and is_running(small, small.restore), text)
    must("systemctl", "stop", small.restore)
    delete_old(small)
    small.add("vm.conf", before)
    must("umount", str(place))
    os.unlink("/var/small.img")


def restore():
    still_saved("after a crash during the start of a restore")
    saved, restored = debian.directory / "saved", debian.directory / "restored"
    code, text = follow(debian, CONTINUE)
    check("the commands do not know whether the guest has run", code == 1 and "perhaps run" in text
          and places(debian) == ["restored"], text)
    # Only this test knows it.
    restored.rename(saved)
    debian.remove("zz-wait.conf")

    say("== restore")
    before = int((STATE / "size").read_text())
    boot = (STATE / "boot").read_text()
    # As if somebody had interrupted the commands: the old data stays there.
    result = start(debian.restore)
    check("the restore starts", result.returncode == 0, result.stderr, debian.why())
    check("the same guest continues",
          wait(lambda: f"GUEST {boot}" in debian.text()[before:], 60), debian.why())
    check("the restored VM has its limits", debian.number("memory.max", debian.restore) ==
          (1024 + 16 + 256) * MIB and (debian.group(debian.restore) / "cpu.max").read_text()
          == "200000 100000\n")
    check("the saved VM has another name", places(debian) == ["restored"], places(debian))
    check("the guest has the network", ping())
    check("a normal start is refused", start(debian.unit).returncode != 0)
    code, text = follow(debian, FROM_DISK)
    check("a start from the disk only puts the old data aside", code == 0 and "runs already" in text
          and places(debian) == ["old-TIME-restored"], text)
    check("the VM still runs", debian.runs_on() and Path(debian.api).exists())
    [old] = debian.directory.glob("old-*")
    old.rename(restored)
    reset = debian.command("reset")
    check("reset", reset.returncode == 0, reset.stderr)
    check("another boot of the guest",
          wait(lambda: list(debian.counts())[-1] != boot, 400), debian.text()[-1000:])

    say("== save it again, while the old data is still there")
    boot = list(debian.counts())[-1]
    check("the guest runs", debian.runs_on(100))
    code, text = follow(debian, SAVE)
    check("it is saved", code == 0 and places(debian) == ["restored", "saved"], text, debian.why())
    result = start(debian.restore)
    check("systemd refuses it", result.returncode != 0 and places(debian) == ["restored", "saved"],
          places(debian))
    # The worst case: only the old data is left, and a start was refused after the guest has run.
    saved.rename(STATE / "newer")
    code, text = follow(debian, CONTINUE)
    check("the old data is not used again", code == 1 and "perhaps run" in text
          and places(debian) == ["restored"] and state(debian.restore) != "active", text)
    (STATE / "newer").rename(saved)
    before = len(debian.text())
    code, text = follow(debian, CONTINUE)
    check("the commands use the newer data", code == 0 and "the saved VM is back" in text
          and places(debian) == ["old-TIME-restored"] * 2, text, places(debian))
    check("the same guest continues",
          wait(lambda: f"GUEST {boot}" in debian.text()[before:], 60), debian.why())
    code, text = follow(debian, CONTINUE)
    check("again: nothing changes", code == 0 and "the saved VM is back" in text and debian.runs_on()
          and places(debian) == ["old-TIME-restored"] * 2, text)
    code, text = follow(debian, "sudo systemctl stop tivisor@vm1")
    check("the documented stop turns the guest off", code == 0 and debian.end() == GOOD, debian.end(), text)
    check("nothing is restored twice", start(debian.restore).returncode != 0)
    code, text = follow(debian, CONTINUE)
    check("and the commands say so", code == 1 and "no complete saved VM" in text, text)
    result = start(debian.unit)
    check("a normal start is possible again", result.returncode == 0, result.stderr)
    check("the guest runs", debian.runs_on(400), debian.why())
    code, text = follow(debian, CONTINUE)
    check("nothing to continue: the VM runs as before", code == 1 and "nothing was changed" in text
          and debian.runs_on(), text)
    must("systemctl", "stop", debian.unit)

    delete_old(debian)

    say("== commands that are interrupted")
    small.log.write_text("")
    must("systemctl", "start", small.unit)
    wait(lambda: "GUEST filled" in small.text(), 200)
    code, text = interrupted(small, SAVE, lambda _: (small.directory / "saved/ram.partial").exists())
    check("an interrupted save", code == 1 and "tivisor save has ended with exit code 130" in text
          and places(small) == [] and state(small.unit) == "active", text, places(small))

    say("== a save that is killed")
    # Not the program that writes: the process of the VM does that.
    process = begin(small, SAVE)
    check("the save has begun", wait((small.directory / "saved/ram.partial").exists))
    os.killpg(process.pid, signal.SIGKILL)
    check("everything was killed", process.wait() == -signal.SIGKILL)
    check("the VM is there, and its data has no final name",
          state(small.unit) == "active" and places(small) == ["saved"]
          and not (small.directory / "saved/state").exists(), places(small))
    # Until the VM has written the files, and is paused for a user who does not exist any more.
    wait(lambda: "Activity:" not in small.command("status").stdout, 60)
    before = sorted((small.directory / "saved").iterdir())
    code, text = follow(small, CONTINUE)
    check("nothing to continue", code == 1 and "perhaps older" in text and "nothing was changed" in text
          and sorted((small.directory / "saved").iterdir()) == before, text)
    code, text = resume(small)
    check("the VM runs on, without its old data", code == 0 and places(small) == ["old-TIME-saved"]
          and "running" in small.command("status").stdout, text, places(small))
    code, text = follow(small, SAVE)
    check("another save after it", code == 0 and places(small) == ["old-TIME-saved", "saved"], text)
    code, text = follow(small, CONTINUE)
    check("the VM continues", code == 0 and "the saved VM is back" in text, text, small.why())
    delete_old(small)

    say("== only the script is killed")
    process = begin(small, SAVE)
    wait((small.directory / "saved/ram.partial").exists)
    os.kill(process.pid, signal.SIGKILL)
    process.wait()
    code, text = follow(small, SAVE)
    check("another save does not disturb the first one", code == 1 and "nothing was changed" in text
          and places(small) == ["saved"], text, places(small))
    check("the first one ends as always", wait_end(small.restore) and small.end().startswith("success")
          and sorted(os.listdir(small.directory / "saved")) == ["ram", "state"], small.why())
    wait(lambda: follow(small, CONTINUE)[0] == 0, 30)
    check("the VM continues after it", places(small) == ["old-TIME-restored"], small.why())
    delete_old(small)

    say("== the VM ends before the saved data have their names")
    process = begin(small, SAVE)

    def status():
        return small.command("status").stdout

    wait(lambda: "saving" in status())
    # The program that would give the names. The VM writes on.
    os.killpg(process.pid, signal.SIGSTOP)
    check("the files are complete", wait(lambda: "paused" in status() and "Activity:" not in status()),
          status())
    os.killpg(process.pid, signal.SIGKILL)
    process.wait()
    must("systemctl", "kill", "--signal=KILL", small.restore)
    wait_end(small.restore)
    code, text = follow(small, CONTINUE)
    check("the command does not give them up", code == 1 and "perhaps complete" in text
          and "nothing was changed" in text and places(small) == ["saved"], text)
    for name in ("ram", "state"):
        path = small.directory / "saved" / name
        path.with_suffix(".partial").rename(path)
    code, text = follow(small, CONTINUE)
    check("they can be used as docs/save-restore.md describes", code == 0 and "the saved VM is back" in text,
          text, small.why())
    code, text = follow(small, SAVE)
    check("another save", code == 0, text)
    delete_old(small)

    say("== a restore that is interrupted")
    # The start takes as long as the test needs.
    go = Path("/run/systemd-tests-go")
    small.add("zz-wait.conf", "[Service]\nTimeoutStartSec=infinity\n"
              f"ExecStartPre=/bin/sh -c 'until [ -e {go} ]; do sleep 0.1; done'\n")
    # Both at once: only the restore may start.
    run("systemctl", "start", "--no-block", small.unit, small.restore)
    check("the restore wins", wait((small.directory / "restored").exists)
          and state(small.unit) == "inactive", small.why())
    before = places(small)
    code, text = interrupted(small, CONTINUE, is_waiting)
    check("an interrupted restore", code in (130, -signal.SIGINT) and places(small) == before
          and state(small.restore) != "failed", text, small.why())
    # Another shell runs the same command.
    with begin(small, CONTINUE) as other:
        check("another one works on the VM", wait(lambda: is_waiting(other))
              and is_locked("/run/tivisor-vm/small"))
        code, text = follow(small, CONTINUE)
        check("not twice at once", code == 1 and "another tivisor-vm" in text and places(small) == before,
              text)
        os.killpg(other.pid, signal.SIGINT)
    code, text = follow(small, FROM_DISK)
    check("no other start meanwhile", code == 1 and places(small) == before, text)
    process = begin(small, CONTINUE)
    check("the same commands wait for it", wait(lambda: is_waiting(process)), small.why())
    go.touch()
    text = process.communicate(timeout=300)[0]
    check("the same commands finish it", process.returncode == 0 and "the saved VM is back" in text
          and "restored" not in places(small), text, small.why())
    small.remove("zz-wait.conf")
    go.unlink()
    say(f"     peak {small.number('memory.peak', small.restore) // MIB} MiB")

    delete_old(small)
    say("== a restored VM that is killed")
    code, text = follow(small, SAVE)
    check("it is saved", code == 0, text)
    must("systemctl", "start", small.restore)
    check("the VM is restored",
          wait(lambda: "restored the saved VM" in journal(small.restore), 60), small.why())
    must("systemctl", "kill", "--signal=KILL", small.restore)
    wait_end(small.restore)
    code, text = follow(small, CONTINUE)
    check("the commands do not use its data again", code == 1 and "perhaps run" in text
          and "restored" in places(small), text)
    check("nothing starts it again", stays(small.restore, "failed"))
    check("no start either", start(small.unit).returncode != 0 and start(small.restore).returncode != 0)
    before = len(places(small))
    code, text = follow(small, FROM_DISK)
    check("its data is put aside", code == 0 and not {"saved", "restored"} & set(places(small))
          and len(places(small)) == before, text, places(small))
    check("a start from the disk", state(small.unit) == "active", small.why())

    say("== a save that nobody can trust")
    wait(lambda: re.search(r"(?m)^State: +running$", small.command("status").stdout), 60)
    real = Path(TIVISOR + ".real")

    def save():
        os.rename(TIVISOR, real)
        # Saves without the last argument, --terminate, and then says that the VM was not ended.
        Path(TIVISOR).write_text(f"#!/bin/bash\n[ $1 = save ] || exec {real} \"$@\"\n"
                                 f"{real} \"${{@:1:$#-1}}\"\nexit 3\n")
        os.chmod(TIVISOR, 0o755)
        result = follow(small, SAVE)
        os.rename(real, TIVISOR)
        return result

    before = len(places(small))
    code, text = save()
    check("the data is put away", code == 1 and "exit code 3" in text and "saved" not in places(small)
          and len(places(small)) == before + 1, text, places(small))
    code, text = follow(small, CONTINUE)
    check("it cannot be continued", code == 1 and "nothing was changed" in text, text)
    check("the VM is paused", "paused" in small.command("status").stdout)
    code, text = resume(small)
    check("the documented command lets it continue", code == 0
          and "running" in small.command("status").stdout, text)

    say("== a save that has failed, but whose data can be used")
    delete_old(small)
    code, text = save()
    found = re.findall(r"(?m)^ *(tivisor terminate .*--unchanged-since .*)$", text)
    check("the message has the command", code == 1 and len(found) == 1, text)
    code, text = Shell(HOME).run(f"sudo -u tivisor-small {found[0]}")
    check("it succeeds", code == 0 and wait_end(small.unit), text)
    [old] = small.directory.glob("old-*-saved")
    code, text = follow(small, "old-TIME-saved", lambda block: block.replace("old-TIME-saved", old.name))
    check("the documented command", code == 0 and places(small) == ["saved"], text)
    code, text = follow(small, CONTINUE)
    check("the saved VM continues", code == 0 and state(small.restore) == "active"
          and "running" in small.command("status").stdout, text, small.why())
    must("systemctl", "stop", small.restore)
    delete_old(small)


def used(vm, unit):
    """What the VM needs in addition to its RAM, without the page cache."""
    file = re.search(r"(?m)^file (\d+)", (vm.group(unit) / "memory.stat").read_text())[1]
    return (vm.number("memory.current", unit) - int(file)) // MIB


def remove(name):
    """The documented command, with a name that somebody has written."""
    return Shell(HOME).run(for_vm(name, REMOVE))


def remove_vm(name):
    vm = Vm(name)
    before = sorted(os.listdir(vm.directory))
    code, text = remove(name)
    left = [path for path in (vm.directory, vm.settings, vm.restore_settings) if path.exists()]
    check(f"{name} is removed", code == 0 and f"the files of the VM {name} are in" in text and not left
          and run("id", vm.user).returncode != 0, text, left)
    [new] = VMS.glob(f"removed-{name}-*")
    check("its files and settings are still there, for root only",
          before == sorted(os.listdir(new / name)) and new.stat().st_mode & 0o777 == 0o700
          and new.owner() == "root" and (new / vm.settings.name).is_dir(), before, os.listdir(new))
    code, text = remove(name)
    check("again: nothing changes", code == 1 and "nothing was changed" in text and new.exists(), text)


def without_name():
    """The commands that are hard to undo only print an error if nobody has written a name."""
    def everything():
        found = [path for place in (VMS, UNITS, Path("/etc/udev/rules.d")) for path in place.rglob("*")]
        return sorted((str(path), path.lstat().st_mtime_ns) for path in found)

    before = everything()
    blocks = [block for block in commands() if "NAME" in block]
    check("the commands that need a name", len(blocks) == 3, blocks)
    for block in blocks:
        code, text = Shell(HOME).run(block)
        check(f"without a name: {block.splitlines()[0]}", code != 0 and "error: " in text
              and everything() == before, text)


def console(name):
    """The documented command, with a terminal. Leaves it with the keys on the page."""
    terminal, other = pty.openpty()
    process = subprocess.Popen(["setsid", "--ctty", "--wait", "sudo", SCRIPT, "console", name],
                               stdin=other, stdout=other, stderr=other)
    os.close(other)
    parts = []

    def read():
        # A guest that starts prints more than the terminal can keep, and the command would wait then.
        try:
            while part := os.read(terminal, 65536):
                parts.append(part)
        except OSError:
            pass  # All programs have closed the other end.

    reader = threading.Thread(target=read)
    reader.start()
    check("the console is connected", wait(lambda: b"To leave, press Ctrl+]" in b"".join(parts)), parts)
    os.write(terminal, b"\x1dq")
    try:
        process.wait(120)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()
    reader.join(120)
    os.close(terminal)
    return process.returncode, b"".join(parts).decode(errors="replace")


def update(vm, shell, good):
    """Another version refuses the saved VM, and the documented way back."""
    good(SAVE, "the VM vm1 is saved, and its service has ended")
    others = set(vm.directory.glob("old-*-restored"))
    kept = Path("/usr/local/lib/tivisor-before-update")
    part = Path(f"{kept}.part")
    old = Path(TIVISOR).read_bytes()
    # One of the files cannot be copied.
    unit, aside = UNITS / "tivisor@.service", UNITS / "aside"
    unit.rename(aside)
    code, seen = shell.run(documented(KEEP_OLD))
    check("a copy that is not complete has another name", code != 0 and part.is_dir()
          and not kept.exists() and "the old version is in" not in seen, seen)
    aside.rename(unit)
    code, seen = shell.run(documented(KEEP_OLD))
    check("it is not used later either", code != 0 and "File exists" in seen
          and not kept.exists() and "the old version is in" not in seen, seen)
    code, seen = shell.run("sudo rm -r /usr/local/lib/tivisor-before-update.part")
    check("it can be deleted", code == 0 and not part.exists(), seen)
    good(KEEP_OLD, f"the old version is in {kept}")
    files = [str(path.relative_to(kept)) for path in kept.rglob("*") if path.is_file()]
    check("the copy is complete", not part.exists() and (kept / "bin/tivisor").read_bytes() == old
          and sorted(files) == ["bin/tivisor", "tivisor-vm",
                                *(f"units/{unit}" for unit in sorted(UNIT_FILES))], files)
    os.unlink(TIVISOR)
    Path(TIVISOR).write_text("#!/bin/sh\necho 'error: this version cannot use it' >&2\nexit 1\n")
    os.chmod(TIVISOR, 0o755)
    code, seen = shell.run(documented(CONTINUE))
    check("another version refuses the saved VM", code == 1 and "this version cannot use it" in seen
          and "has not run" in seen and '"Updating TiVisor"' in seen and "saved" in places(vm), seen)
    code, seen = shell.run(documented(KEEP_OLD))
    check("the copy of the old version is not replaced", code != 0 and "not empty" in seen
          and "the old version is in" not in seen and (kept / "bin/tivisor").read_bytes() == old
          and len(list(kept.iterdir())) == 3, seen)
    shutil.rmtree(part)
    good(OLD_BACK)
    check("the old version is back", Path(TIVISOR).read_bytes() == old)
    good(CONTINUE, "the saved VM is back")
    # As at the end of the update.
    shutil.rmtree(kept)
    # The tests after this one count those that were there before.
    for path in set(vm.directory.glob("old-*-restored")) - others:
        path.rename(STATE / f"update-{path.name}")


def guide():
    say("== the commands of docs/systemd.md")
    # Space for another disk.
    shutil.rmtree(debian.directory)
    must("fstrim", "/")
    for unit in UNIT_FILES:
        (UNITS / unit).unlink()
    os.unlink(TIVISOR)
    os.unlink(SCRIPT)
    disk = HOME / "disk.raw"
    must("dd", f"if={BLOCK}", f"of={disk}", "bs=1M", "conv=sparse", "status=none")
    must("dd", f"if={SOURCE}/partitions", f"of={disk}", "conv=notrunc", "status=none")
    must("chown", f"{ADMIN}:{ADMIN}", str(disk))
    vm = Vm("vm1")
    vm.log.write_text("")
    shell = Shell(HOME)

    def good(words, result=""):
        """Runs the next commands, which contain these words."""
        code, text = shell.run(documented(words))
        return check(words, code == 0 and result in text and "error:" not in text,
                     f"exit code {code}", text, vm.why())

    # A strict administrator. This must not close the directories for the user of the VM.
    shell.run("umask 077")
    good("sudo install -m 755 target/release/tivisor /usr")
    without_name()
    good(SETUP, "the VM vm1 is ready")
    setup = documented(SETUP)

    def files():
        return [(path, os.stat(path).st_ino, os.stat(path).st_mtime_ns)
                for path in (vm.directory, vm.directory / "disk.raw", vm.settings / "vm.conf")]

    before = files()
    code, text = shell.run(setup)
    check("the setup does not change a VM that exists", code == 1 and "exists already" in text
          and files() == before, text)
    check("everybody can read the settings", (vm.settings / "vm.conf").stat().st_mode & 0o777 == 0o644)
    for name in ("saved", "restored", "Vm1", "a-b"):
        code, text = Shell(HOME).run(for_vm(name, SETUP))
        check(f"no VM with the name {name}", code in (1, 2) and "error: the name" in text
              and not (VMS / name).exists(), text)

    say("== a setup that fails")
    setup = for_vm("vm2", SETUP)
    broken = Shell(HOME)
    # Too little for the disk.
    broken.run("ulimit -f 2000")
    code, text = broken.run(setup)
    check("it does not go on", code != 0 and "is not complete" in text and "ready" not in text, text)
    code, text = broken.run(setup)
    check("again: nothing changes", code == 1 and "so nothing was changed" in text, text)
    check("no start", start("tivisor@vm2").returncode != 0
          and "Assertion failed" in journal("tivisor@vm2"), journal("tivisor@vm2"))
    # As if an earlier removal had stopped here.
    must("userdel", "tivisor-vm2")
    remove_vm("vm2")
    setup = for_vm("vm4", SETUP)
    # Not the whole disk again: the disk of this VM has a limit.
    part = HOME / "part.raw"
    must("sh", "-c", f"head -c 200M {disk} >{part}")
    with subprocess.Popen(["sudo", SCRIPT, "create", "vm4", str(part)], text=True,
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as first:
        wait((VMS / "vm4").exists)
        code, text = Shell(HOME).run(setup)
        check("two at once", code == 1 and "another tivisor-vm" in text and "not complete" not in text,
              text)
        text = first.communicate()[0]
        check("the first one is complete", first.returncode == 0 and "the VM vm4 is ready" in text, text)
    remove_vm("vm4")
    part.unlink()
    for path in VMS.glob("removed-vm*/vm*/disk.raw"):
        path.unlink()
    must("fstrim", "/")

    say("== the commands of docs/systemd.md, continued")
    disk.unlink()
    vm.record(f"StandardOutput=append:{vm.log}")
    code, seen = shell.run(documented(CONTINUE))
    check("no restore before a save", code == 1 and "no complete saved VM" in seen, seen)
    code, seen = shell.run(documented(SAVE))
    check("no save before a start", code == 1 and "tivisor save has ended with exit code 1" in seen
          and places(vm) == [], seen)
    good("sudo systemctl start tivisor@vm1", "State:")
    check("the guest runs", wait(lambda: "login:" in vm.text(), 400), vm.text()[-1000:])
    good(SAVE, "the VM vm1 is saved, and its service has ended")
    # This guest has just written to its disk, in contrast to the one with the record.
    code, seen = shell.run(documented(IS_UNCHANGED))
    check("the disk is not newer than the saved data", code == 0
          and not seen.startswith(str(vm.directory)), seen)
    # No other wait here: that is the task of the commands.
    check("the VM has ended normally", vm.end() == GOOD, vm.end(), vm.why())
    code, seen = shell.run(documented(SAVE))
    check("another save changes nothing", "saved already" in seen
          and code == 0 and (vm.directory / "saved/state").exists(), seen)

    say("== a start from the disk that fails, and a restore, with a journal for the VM")
    vm.record("StandardOutput=journal\nLogNamespace=tivisor-%i")
    text = (vm.settings / "vm.conf").read_text()
    vm.add("vm.conf", text.replace("--disk /var", "--read-only-disk /var"))
    code, seen = shell.run(documented(CONTINUE))
    check("the command shows the reason", code == 1 and "status=1/FAILURE" in seen
          and "hint: give the same --disk" in seen and "has not run" in seen
          and "ownership record" not in seen, seen)
    vm.add("vm.conf", text.replace("--disk /var", "--dsk /var"))
    (vm.directory / "saved").rename(STATE / "saved")
    code, seen = follow(vm, FROM_DISK)
    check("a start from the disk that fails is an error, with the reason", code == 1
          and "status=2/INVALIDARGUMENT" in seen and "has ended again already" in seen, seen)
    must("systemctl", "reset-failed", vm.unit)
    (STATE / "saved").rename(vm.directory / "saved")
    vm.add("vm.conf", text)

    say("== the commands of docs/systemd.md, continued")
    good(CONTINUE, "the saved VM is back")
    code, seen = remove("vm1")
    check("a restored VM that runs is not removed", code == 1 and "still runs" in seen
          and (vm.directory / "disk.raw").exists() and (vm.settings / "vm.conf").exists(), seen)
    good(SAVE, "the VM vm1 is saved, and its service has ended")
    good(CONTINUE, "the saved VM is back")
    check("no data was deleted", places(vm) == ["old-TIME-restored"] * 2, places(vm))
    update(vm, shell, good)
    # This guest does not have the service that counts. The first of these messages can be on two lines.
    check("the guest has started what reacts to its power button", wait(lambda: re.search(
        r"Started .*systemd-logind|Reached target .*(multi-user|graphical)", vm.text()), 400),
          vm.text()[-2000:], vm.why())
    result = vm.command("power-button")
    check("tivisor power-button", result.returncode == 0, result.stderr)
    check("the service ends when the guest is off", wait_end(vm.restore) and vm.end() == GOOD,
          vm.end(), vm.why())
    check("a normal start after it", start(vm.unit).returncode == 0, vm.why())
    wait(lambda: "running" in vm.command("status").stdout, 60)
    good(SAVE, "the VM vm1 is saved, and its service has ended")
    code, seen = shell.run(documented(FROM_DISK))
    check("not without its name in the command", code == 2 and "only lowercase" in seen
          and "saved" in places(vm), seen)
    code, seen = follow(vm, FROM_DISK)
    check(FROM_DISK, code == 0 and "old-" in seen and "It is running" in seen, seen)
    check("a saved VM is given up", places(vm) == ["old-TIME-restored"] * 2 + ["old-TIME-saved"],
          places(vm))
    check("and the VM starts from its disk", state(vm.unit) == "active", vm.why())
    newest = max(vm.directory.glob("old-*-saved"))
    check("the disk is newer as soon as the guest has started", wait(lambda: "disk.raw" in Shell(HOME).run(
        documented(IS_UNCHANGED).splitlines()[0].replace("saved", newest.name))[1], 200))
    code, seen = console("vm1")
    check("the console", code == 0, seen)
    good("sudo systemctl stop tivisor@vm1")
    remove_vm("vm1")
    must("systemctl", "stop", "systemd-journald@tivisor-vm1.socket",
         "systemd-journald-varlink@tivisor-vm1.socket", "systemd-journald@tivisor-vm1.service")
    check("the journal of the VM has the documented name", [
        path for place in ("/var/log/journal", "/run/log/journal")
        for path in Path(place).glob("*.tivisor-vm1")])
    # 2 GB, and the copy of a whole disk comes next.
    for path in [*VMS.glob("removed-vm*"), *STATE.glob("update-old-*")]:
        shutil.rmtree(path)
    must("fstrim", "/")


def copy_device():
    """The copy of a block device in docs/systemd.md, and the way back."""
    page = (SOURCE / "systemd.md").read_text()
    name = Path(BLOCK).name
    copies = VMS / "copies-block"

    def command(start):
        [found] = re.findall(f"`({re.escape(start)}[^`]*)`", page)
        return found.replace("vm1", "block").replace("NAME", name)

    def only_device(text):
        """The VM has no other disk, so this replaces the second command."""
        lines = text.splitlines()
        [index] = [index for index, line in enumerate(lines) if " cp -P " in line]
        lines[index] = "    " + command("sudo cp -L ")
        return "\n".join(lines)

    def is_same():
        return run("cmp", BLOCK, str(copies / name)).returncode == 0

    code, text = follow(block, COPY, only_device)
    check("the copy of a block device is a normal file with its name", code == 0
          and [path.name for path in copies.iterdir()] == [name]
          and stat.S_ISREG((copies / name).lstat().st_mode) and is_same(), text)
    must("dd", "if=/dev/urandom", f"of={BLOCK}", "bs=1M", "count=4", "conv=notrunc,fsync", "status=none")
    check("the device has changed", not is_same())
    code, text = Shell(HOME).run(command("sudo dd if="))
    check("and gets the content of the copy again", code == 0 and is_same()
          and stat.S_ISBLK(os.stat(BLOCK).st_mode), text)
    result = start(block.unit)
    check("the VM starts from it", result.returncode == 0 and block.runs_on(400), result.stderr,
          block.why())
    must("systemctl", "stop", block.unit)
    shutil.rmtree(copies)


def others():
    say("== the disk of a VM is a block device")
    block.create(
        "--firmware /usr/local/share/tivisor/OVMF.fd --cpus 2 --memory-mib 1024",
        f"--disk {BLOCK} --read-only-disk {VMS}/seed.iso",
        1024 + 16 + 256,
        f"\nDeviceAllow={BLOCK} rw\n",
    )
    vm_conf = block.settings / "vm.conf"
    block.add("vm.conf", re.sub(r"(?m)^ReadWritePaths=.*\n", "", vm_conf.read_text()))
    must("dd", f"if={SOURCE}/partitions", f"of={BLOCK}", "conv=notrunc,fsync", "status=none")
    device = os.path.realpath(BLOCK)
    rules = Path("/etc/udev/rules.d/99-tivisor.rules")

    def rule(path):
        return follow(block, UDEV, lambda text: text.replace("/dev/DISK", path))

    other = Path("/etc/udev/rules.d/zz-test.rules")
    other.write_text('KERNEL=="vda", ENV{ID_SERIAL}="guest-disk"\n')
    must("udevadm", "control", "--reload")
    must("udevadm", "trigger", "--settle", "/dev/vda")
    code, text = rule(device)
    check("no rule if two disks have the same number", code == 1 and "2 disks have" in text
          and not rules.exists(), text)
    other.unlink()
    must("udevadm", "control", "--reload")
    must("udevadm", "trigger", "--settle", "/dev/vda")
    code, text = rule(device)
    check("the documented rule for udev", code == 0 and '"guest-disk"' in rules.read_text()
          and " tivisor-block " in text.splitlines()[-1], text)
    parts = [path for path in Path("/dev").glob(Path(device).name + "?*")]
    check("the partitions still belong to root", parts and all(path.stat().st_uid == 0 for path in parts),
          parts)
    before = rules.read_text()
    code, text = rule(str(parts[0]))
    check("no rule for a partition", code == 1 and "not a whole disk" in text
          and rules.read_text() == before, text)
    code, text = rule(device)
    check("no second rule", code == 1 and "already has" in text and rules.read_text() == before, text)
    result = start(block.unit)
    check("the VM starts", result.returncode == 0, result.stderr, block.why())
    check("the guest runs", block.runs_on(400), block.text()[-1000:], block.why())
    must("systemctl", "stop", block.unit)
    check("it ends normally", block.end() == GOOD, block.end(), block.why())
    copy_device()

    say("== the output of the guest in a journal of its own")
    small.record("StandardOutput=journal\nLogNamespace=tivisor-%i")
    must("systemctl", "start", small.unit)

    def own():
        return run("journalctl", "--namespace=tivisor-small", "-o", "cat", "--no-pager").stdout

    check("the guest is there", wait(lambda: "GUEST filled" in own(), 200), own())
    check("and not in the normal journal", "GUEST filled" not in run(
        "journalctl", "-o", "cat", "--no-pager").stdout)
    must("systemctl", "stop", small.unit)
    for number in range(3):
        result = start(small.unit)
        check(f"start {number + 1} right after a stop", result.returncode == 0, result.stderr,
              run("journalctl", "-n", "40", "-o", "cat", "--no-pager").stdout)
        check("it runs", wait(lambda: "running" in small.command("status").stdout), small.why())
        must("systemctl", "stop", small.unit)
    small.record(f"StandardOutput=append:{small.log}")

    text = run("journalctl", "--no-pager", "-o", "cat").stdout
    check("no warning about a variable", "unset environment variable" not in text,
          [line for line in text.splitlines() if "unset environment" in line][:3])

    say("== the two units have the same settings")
    texts = []
    for name in ("tivisor@.service", "tivisor-restore@.service"):
        text = (SOURCE / name).read_text().split("[Service]")[1].split("[Install]")[0]
        text = text.replace("\\\n", "")
        lines = [line for line in text.splitlines() if line and line[0] not in "# "]
        texts.append([line for line in lines if not line.startswith(("Exec", "EnvironmentFile="))])
    check("the same, except for the commands", texts[0] == texts[1], texts)


def disk_speed():
    say("== limits for the speed of disks")
    [lines] = re.findall(r"(?m)^((?:IO\w+Max=.*\n)+)", (SOURCE / "systemd.md").read_text())
    [change] = re.findall(r"`(sudo systemctl set-property [^`]*)`", (SOURCE / "systemd.md").read_text())
    example = "/dev/vg0/vm1"
    file = str(small.directory / "disk.raw")
    for vm, path, device in ((block, BLOCK, os.path.realpath(BLOCK)), (small, file, "/dev/vda")):
        vm.add("zz-limit.conf", "[Service]\n" + lines.replace(example, path))
        result = start(vm.unit)
        check("the VM starts", result.returncode == 0, result.stderr, vm.why())
        number = os.stat(device).st_rdev
        device = f"{os.major(number)}:{os.minor(number)}"

        def limit(vm=vm):
            return (vm.group() / "io.max").read_text()

        expected = f"{device} rbps=100000000 wbps=100000000 riops=1000 wiops=1000\n"
        check(f"the documented limits for {path}", limit() == expected, limit(), lines)
        code, text = Shell(HOME).run(change.replace(example, path).replace("vm1", vm.name))
        check("the documented change", code == 0 and f"{device} rbps=100000000 wbps=20000000 " in limit(),
              text, limit())
        must("systemctl", "stop", vm.unit)
        vm.remove("zz-limit.conf")


def links():
    say("== links and other places")
    saved, restored = small.directory / "saved", small.directory / "restored"
    for link in (saved, restored):
        link.symlink_to("/mnt/not-mounted")
        check(f"{link.name} is a link to nothing: no start", start(small.unit).returncode != 0)
        run("systemctl", "stop", small.unit)
        link.unlink()
    other = VMS / "other-place"
    other.mkdir()
    (other / "state").touch()
    saved.symlink_to(other)
    check("no restore through a link", start(small.restore).returncode != 0 and saved.is_symlink()
          and not restored.exists())
    saved.unlink()

    say("== the files of the VMs are on another file system")
    must("truncate", "-s", "500M", "/var/large.img")
    must("mkfs.ext4", "-q", "/var/large.img")
    must("mount", "-o", "loop", "/var/large.img", str(VMS))
    vm = Vm("vm3")
    disk = HOME / "disk.raw"
    must("truncate", "-s", "64M", str(disk))
    code, text = follow(vm, SETUP)
    check("the setup", code == 0 and "the VM vm3 is ready" in text and is_mounted(VMS), text)
    must("umount", str(VMS))
    check("no start if it is not mounted", start(vm.unit).returncode != 0 and not is_mounted(VMS),
          vm.why())
    code, text = follow(vm, SETUP)
    check("no other VM with the same name", code == 1 and "exists, but not" in text
          and not vm.directory.exists(), text)
    code, text = remove("vm3")
    check("and it is not removed", code == 1 and vm.settings.exists(), text)
    must("mount", "-o", "loop", "/var/large.img", str(VMS))
    check("the VM is there again", (vm.directory / "vm").exists())
    remove_vm("vm3")
    must("umount", str(VMS))

    used = set(used_blocks.read_text().split("\n")) - {""}
    # scripts/systemd-variables-tests-in-vm.py uses all of these.
    [part] = re.findall(r"(?ms)^## A VM that keeps its UEFI variables\n.*?^## ", (SOURCE / "systemd.md").read_text())
    others = commands(part)
    never = [block for block in commands() if not any(words in block for words in used)
             and block not in others and "cargo build" not in block and "tivisor-vm console" not in block]
    check("every block of commands was used, except for the build and the console", not never, *never)


def process_left():
    """systemd gives up waiting for the process, as for one that hangs in the kernel."""
    say("== a service that has failed while a process is left")
    delete_old(small)
    # Without a signal that ends it, because TiVisor ends at once if the guest has no power button.
    small.add("zz-left.conf", "[Service]\nKillSignal=SIGCONT\nSendSIGKILL=no\nTimeoutStopSec=1\n")

    def leave(unit):
        """The control group, whose process does nothing until it is killed."""
        group = small.group(unit)
        must("systemctl", "stop", unit)
        pids = (group / "cgroup.procs").read_text().split()
        for pid in pids:
            os.kill(int(pid), signal.SIGSTOP)
        check(f"{unit} has failed, and a process is left", state(unit) == "failed" and len(pids) == 1
              and "populated 1" in (group / "cgroup.events").read_text()
              and not Path(small.api).exists(), small.why())
        code, text = follow(small, LEAVE)
        check("the documented command before it does not end the process", code == 0 and state(unit) == "failed"
              and group.exists(), text)
        code, text = follow(small, LEFT)
        check("the documented command shows it", code == 0 and text.split()
              == [str(small.directory), str(group).removeprefix("/sys/fs/cgroup")], text)
        return group

    def refused(what, unit):
        before = places(small)
        for words in (SAVE, CONTINUE, FROM_DISK, REMOVE):
            code, text = follow(small, words)
            check(f"{what}: {words}", code == 1 and f"nothing was changed: {unit.split('.')[0]} has" in text
                  and "still has a process" in text and places(small) == before and small.settings.exists()
                  and run("id", small.user).returncode == 0, text, places(small))

    def end(group, unit):
        for pid in (group / "cgroup.procs").read_text().split():
            os.kill(int(pid), signal.SIGKILL)
        check("the group disappears with its process", wait(lambda: not group.exists())
              and not show(unit, "ControlGroup"))
        code, text = follow(small, LEFT)
        check("the documented command shows no process", code == 0
              and text.split() == [str(small.directory)], text)
        # systemd says nothing about it, so this must not look the same.
        code, text = Shell(HOME).run(for_vm("nothere", LEFT))
        check("the documented command fails for a wrong name", code != 0 and "nothere" in text, text)

    code, text = follow(small, FROM_DISK)
    check("the VM starts", code == 0, text)
    group = leave(small.unit)
    refused("failed", small.unit)
    must("systemctl", "daemon-reload")
    must("systemctl", "daemon-reexec")
    refused("after a restart of systemd", small.unit)
    must("systemctl", "reset-failed", small.unit)
    check("it is inactive", state(small.unit) == "inactive")
    refused("inactive", small.unit)
    end(group, small.unit)

    code, text = follow(small, FROM_DISK)
    check("then the VM starts again", code == 0, text)
    code, text = follow(small, SAVE)
    check("it is saved", code == 0 and places(small) == ["saved"], text)
    code, text = follow(small, CONTINUE)
    check("it continues", code == 0, text)
    group = leave(small.restore)
    # The data of this start must not get its old name.
    [old] = small.directory.glob("old-*")
    old.rename(small.directory / "restored")
    refused("the other service", small.restore)
    end(group, small.restore)
    code, text = follow(small, FROM_DISK)
    check("the VM starts from its disk", code == 0, text)
    small.remove("zz-left.conf")
    must("systemctl", "stop", small.unit)
    delete_old(small)


def wrong_place():
    say("== this script on another machine")
    before = (STATE / "phase").read_text()
    empty = STATE / "empty"
    empty.touch()
    real = os.path.realpath(SERIAL)
    script = f"mount --bind {empty} {real} && exec timeout 20 python3 {os.path.abspath(__file__)}"
    result = run("unshare", "--mount", "sh", "-c", script)
    check("it ends without a change", result.returncode == 1 and "error: only" in result.stderr
          and (STATE / "phase").read_text() == before, result.stdout, result.stderr)


PHASES = [
    [install, restrictions, normal, limits, save_and_leave, new_machine_id],
    [restore_fails],
    [ownership, no_space, restore, process_left, guide, others, disk_speed, links, wrong_place],
]


def main():
    global out
    # Before anything changes.
    try:
        serial = SERIAL.read_text().strip()
    except OSError as error:
        serial = str(error)
    if serial != MARK:
        sys.exit("error: only scripts/systemd-tests.sh may run this, in its VM")
    # Not as the controlling terminal.
    out = open(os.open("/dev/ttyS1", os.O_WRONLY | os.O_NOCTTY), "w", buffering=1)
    STATE.mkdir(exist_ok=True)
    phase_file = STATE / "phase"
    phase = int(phase_file.read_text()) if phase_file.exists() else 0
    phases = PHASES
    if (SOURCE / "systemd-variables-tests-in-vm.py").exists():
        specification = importlib.util.spec_from_file_location(
            "variables", SOURCE / "systemd-variables-tests-in-vm.py")
        module = importlib.util.module_from_spec(specification)
        specification.loader.exec_module(module)
        phases = module.PHASES
    # Before the tests, so that a crash of the VM does not repeat them.
    phase_file.write_text(str(phase + 1))
    os.sync()
    if not os.path.exists("/dev/kvm"):
        check("this VM can run VMs: there is no /dev/kvm, so nothing was tested", False)
        must("systemctl", "poweroff")
        return
    if phase >= len(phases):
        check("the VM only restarts when a test does it", False)
    else:
        for part in phases[phase]:
            try:
                part()
            except Exception:
                check(part.__name__, False, traceback.format_exc())
            # The script limits the size of this disk.
            used = shutil.disk_usage("/").used // 2**20
            say(f"     after {part.__name__}: {used} MiB of the disk are in use")
        os.sync()
    if phase + 1 < len(phases):
        must("systemctl", "reboot")
    else:
        say(f"all tests have ended, {results()} failed")
        must("systemctl", "poweroff")


main()
