#!/usr/bin/python3
"""The tests of scripts/systemd-tests.sh. They run as root in its VM, which they change and restart.

Never run this anywhere else. It ends at once if the machine does not have the serial number that
scripts/systemd-tests.sh gives to its VM.
"""

import os
import re
import shutil
import signal
import subprocess
import sys
import textwrap
import time
import traceback
from pathlib import Path

SOURCE = Path("/srv")
STATE = Path("/var/lib/systemd-tests")
UNITS = Path("/etc/systemd/system")
VMS = Path("/var/lib/tivisor")
TIVISOR = "/usr/local/bin/tivisor"
BLOCK = "/dev/disk/by-id/virtio-guest-disk"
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
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if condition():
            return True
        time.sleep(0.2)
    return bool(condition())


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

    def runs_on(self, seconds=30):
        """Whether the guest still counts."""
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
    for unit in ("tivisor@.service", "tivisor-restore@.service"):
        must("install", "-m", "644", str(SOURCE / unit), str(UNITS / unit))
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

    time.sleep(20)
    begin = time.monotonic()
    must("systemctl", "stop", debian.unit)
    check("systemctl stop turns the guest off", debian.end() == GOOD, debian.end(), debian.why(),
          debian.text()[-2000:])
    say(f"     after {time.monotonic() - begin:.0f} s")
    check("the socket has gone", not Path(debian.api).parent.exists())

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
    time.sleep(3)
    check("nothing starts it again", state(small.unit) == "failed")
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
    time.sleep(3)
    check("nothing starts it again", state(debian.unit) == "inactive")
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
    time.sleep(5)
    check("the enabled VM has not started", state(debian.unit) == "inactive", debian.why())
    check("its guest did nothing", len(debian.text()) == int((STATE / "size").read_text()))
    check("its disk is as before", os.stat(debian.directory / "disk.raw").st_mtime_ns == int(
        (STATE / "disk").read_text()))
    # Otherwise the unit was perhaps not enabled.
    text = run("journalctl", "-b", "-u", debian.unit, "-o", "cat").stdout
    check("because it was refused", "Assertion failed for tivisor@debian.service" in text, text)


def commands():
    """The blocks of commands in docs/systemd.md."""
    text = (SOURCE / "systemd.md").read_text()
    return [textwrap.dedent(block) for _, block in
            re.findall(r"(?ms)^( *)```sh\n(.*?)^\1```", text)]


# The words with which documented() finds the commands for each task.
SETUP = "useradd"
REMOVE = "removed-$name"
SAVE = "tivisor save"
CONTINUE = "has_not_run()"
FROM_DISK = "for data in saved restored"
UDEV = "udevadm trigger"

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

    def __init__(self, name, directory="/", user=ADMIN):
        # Without editing, it does not repeat the commands in its output.
        self.process = subprocess.Popen(
            ["runuser", "-u", user, "--", "bash", "--norc", "--noprofile", "--noediting", "-i"],
            cwd=directory, text=True,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        self.run(f"PS1= PS2=\nname={name}")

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


def follow(vm, words, change=lambda block: block):
    """Runs the documented commands for a VM."""
    return Shell(vm.name, HOME).run(change(documented(words).replace("-- NAME <<", f"-- {vm.name} <<")))


def interrupted(vm, words, condition):
    """Runs the documented commands, with Ctrl-C as soon as the condition is true."""
    block = documented(words).replace("sudo sh", "sh")
    process = subprocess.Popen(["bash", "-c", block], env={**os.environ, "name": vm.name}, text=True,
                               stdout=subprocess.PIPE, stderr=subprocess.STDOUT, start_new_session=True)
    is_true = wait(condition, 60)
    os.killpg(process.pid, signal.SIGINT)
    text = process.communicate(timeout=300)[0]
    check(f"the commands were interrupted in time: {words}", is_true, text)
    return process.returncode, text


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
                           ("tivisor@.service", "examples/systemd"),
                           ("tivisor-restore@.service", "examples/systemd"),
                           ("vm.conf", "examples/systemd")):
        (HOME / target).mkdir(parents=True, exist_ok=True)
        shutil.copy(SOURCE / source, HOME / target)
    must("chown", "-R", f"{ADMIN}:{ADMIN}", str(HOME.parent))


def not_restored(what, reason=""):
    """The guest has not run, and the documented commands say so. The data stays complete, nothing else
    can use it, and the same commands can try it again."""
    code, text = follow(debian, CONTINUE)
    check(f"{what}: the commands say that the guest has not run", code == 1 and reason in text
          and "the guest has not run, and the saved VM is complete" in text, text, debian.why())
    check(f"{what}: it is complete and has its first name", places(debian) == ["saved"]
          and sorted(os.listdir(debian.directory / "saved")) == ["ram", "state"], places(debian))
    check(f"{what}: no start", start(debian.unit).returncode != 0)
    # systemd refuses the sixth start within 10 seconds.
    time.sleep(5)


def restore_fails():
    still_saved("while the VM was saved")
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
    not_restored("exit code 1", "status=1/FAILURE")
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

    say("== the host crashes between the new name and the start of TiVisor")
    debian.add("zz-wait.conf", "[Service]\nExecStartPre=/bin/sleep 1000\n")
    # From here on, only the service itself writes the names to the disk.
    os.sync()
    must("systemctl", "start", "--no-block", debian.restore)
    check("the saved VM has its second name", wait(restored.exists))
    time.sleep(2)
    # The results of the tests, but not the names.
    for path in STATE.iterdir():
        with open(path) as file:
            os.fsync(file)
    Path("/proc/sysrq-trigger").write_text("b")
    time.sleep(60)
    check("the host crashed", False)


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
    check("its data is not put away for a start from the disk", code == 1 and "nothing was changed" in text
          and places(debian) == ["restored"], text)
    check("the VM still runs", debian.runs_on() and Path(debian.api).exists())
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
    time.sleep(20)
    code, text = Shell("debian").run(documented("sudo systemctl stop"))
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
    code, text = interrupted(small, SAVE, (small.directory / "saved").exists)
    check("an interrupted save", code != 0 and "error: tivisor save has ended with exit code" in text
          and "saved" not in places(small) and state(small.unit) == "active", text, places(small))
    say("     " + " / ".join(text.strip().splitlines()[-3:]))
    say(f"     {places(small)}, {small.command('status').stdout.splitlines()[:3]}")
    code, text = follow(small, SAVE)
    check("another save after it", code == 0 and "saved" in places(small), text)
    small.add("zz-wait.conf", "[Service]\nExecStartPre=/bin/sleep 10\n")
    # Both at once: only the restore may start.
    run("systemctl", "start", "--no-block", small.unit, small.restore)
    check("the restore wins", wait((small.directory / "restored").exists)
          and state(small.unit) == "inactive", small.why())
    before = places(small)
    code, text = interrupted(small, CONTINUE, lambda: time.sleep(1) or True)
    check("an interrupted restore", code != 0 and places(small) == before
          and state(small.restore) != "failed", text, small.why())
    # Another shell runs the same commands.
    with subprocess.Popen(["flock", "-o", str(small.directory), "sleep", "1000"]) as other:
        time.sleep(1)
        code, text = follow(small, CONTINUE)
        check("not twice at once", code == 1 and "another shell" in text and places(small) == before, text)
        other.terminate()
    code, text = follow(small, FROM_DISK)
    check("no other start meanwhile", code == 1 and places(small) == before, text)
    code, text = follow(small, CONTINUE)
    check("the same commands finish it", code == 0 and "the saved VM is back" in text
          and "restored" not in places(small), text, small.why())
    small.remove("zz-wait.conf")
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
    time.sleep(3)
    check("nothing starts it again", state(small.restore) == "failed")
    check("no start either", start(small.unit).returncode != 0 and start(small.restore).returncode != 0)
    before = len(places(small))
    code, text = follow(small, FROM_DISK)
    check("its data is put away", code == 0 and not {"saved", "restored"} & set(places(small))
          and len(places(small)) == before, text, places(small))
    check("a start from the disk", start(small.unit).returncode == 0, small.why())

    say("== a save that nobody can trust")
    wait(lambda: Path(small.api).exists(), 30)
    real = Path(TIVISOR + ".real")
    os.rename(TIVISOR, real)
    # Saves without the last argument, --terminate, and then says that the VM was not ended.
    Path(TIVISOR).write_text(f"#!/bin/bash\n[ $1 = save ] || exec {real} \"$@\"\n"
                             f"{real} \"${{@:1:$#-1}}\"\nexit 3\n")
    os.chmod(TIVISOR, 0o755)
    before = len(places(small))
    code, text = follow(small, SAVE)
    os.rename(real, TIVISOR)
    check("the data is put away", code == 1 and "exit code 3" in text and "saved" not in places(small)
          and len(places(small)) == before + 1 and "saved. Error" not in text, text, places(small))
    code, text = follow(small, CONTINUE)
    check("it cannot be continued", code == 1 and "nothing was changed" in text, text)
    [resume] = re.findall(r"`(sudo -u [^`]*/tivisor resume [^`]*)`", (SOURCE / "systemd.md").read_text())
    check("the VM is paused", "paused" in small.command("status").stdout)
    code, text = Shell("small").run(resume)
    check("the documented command lets it continue", code == 0
          and "running" in small.command("status").stdout, text)
    must("systemctl", "stop", small.unit)
    delete_old(small)


def used(vm, unit):
    """What the VM needs in addition to its RAM, without the page cache."""
    file = re.search(r"(?m)^file (\d+)", (vm.group(unit) / "memory.stat").read_text())[1]
    return (vm.number("memory.current", unit) - int(file)) // MIB


def remove(name):
    """The documented command, with a name that somebody has written."""
    return Shell("", HOME).run(documented(REMOVE).replace("-- NAME <<", f"-- {name} <<"))


def remove_vm(name):
    vm = Vm(name)
    code, text = Shell(name, HOME).run(documented(REMOVE))
    check(f"{name} is not removed without its name in the command", code == 1
          and "nothing was changed" in text and vm.directory.exists(), text)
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
    """Every block that uses the name only prints an error without it."""
    def everything():
        found = [path for place in (VMS, UNITS, Path("/etc/udev/rules.d")) for path in place.rglob("*")]
        return sorted((str(path), path.lstat().st_mtime_ns) for path in found)

    before = everything()
    blocks = [block for block in commands() if "${name:?}" in block]
    check("the commands that use the name", len(blocks) == 7 and not any(
        re.search(r"tivisor[@-]\$name|-- \"\$name\"", re.sub(r"(?s)<<'END'.*?^END$", "", block, flags=re.M))
        for block in commands()), len(blocks))
    for block in blocks:
        code, text = Shell("", HOME).run(block)
        check(f"without a name: {block.splitlines()[0]}", code != 0 and "parameter null" in text
              and everything() == before, text)


def guide():
    say("== the commands of docs/systemd.md")
    # Space for another disk.
    shutil.rmtree(debian.directory)
    must("fstrim", "/")
    for unit in ("tivisor@.service", "tivisor-restore@.service"):
        (UNITS / unit).unlink()
    os.unlink(TIVISOR)
    disk = HOME / "disk.raw"
    must("dd", f"if={BLOCK}", f"of={disk}", "bs=1M", "conv=sparse", "status=none")
    must("dd", f"if={SOURCE}/partitions", f"of={disk}", "conv=notrunc", "status=none")
    must("chown", f"{ADMIN}:{ADMIN}", str(disk))
    vm = Vm("vm1")
    vm.log.write_text("")
    shell = Shell("", HOME)

    def good(words, result=""):
        """Runs the next commands, which contain these words."""
        code, text = shell.run(documented(words))
        return check(words, code == 0 and result in text and "error:" not in text,
                     f"exit code {code}", text, vm.why())

    # A strict administrator. This must not close the directories for the user of the VM.
    shell.run("umask 077")
    good("sudo install -m 755")
    without_name()
    good("name=vm1")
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
        code, text = Shell(name, HOME).run(setup)
        check(f"no VM with the name {name}", code == 1 and "name is not possible" in text
              and not (VMS / name).exists(), text)

    say("== a setup that fails")
    new = (VMS / "vm2", UNITS / "tivisor@vm2.service.d", UNITS / "tivisor-restore@vm2.service.d")
    code, text = Shell("vm2", "/srv").run(setup.replace("disk.raw <<", f"{disk} <<"))
    check("in another directory: nothing changes", code == 1 and "source of TiVisor" in text
          and not any(place.exists() for place in new), text)
    broken = Shell("vm2", HOME)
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

    say("== the commands of docs/systemd.md, continued")
    disk.unlink()
    vm.record(f"StandardOutput=append:{vm.log}")
    code, seen = shell.run(documented(CONTINUE))
    check("no restore before a save", code == 1 and "no complete saved VM" in seen, seen)
    code, seen = shell.run(documented(SAVE))
    check("no save before a start", re.search("error: tivisor save has ended with exit code [1-9]", seen)
          and "the VM is saved" not in seen and places(vm) == [], seen)
    good("sudo systemctl start", "State:")
    check("the guest runs", wait(lambda: "login:" in vm.text(), 400), vm.text()[-1000:])
    good(SAVE, "the VM is saved, and its service has ended")
    # No other wait here: that is the task of the commands.
    check("the VM has ended normally", vm.end() == GOOD, vm.end(), vm.why())
    code, seen = shell.run(documented(SAVE))
    check("another save tells that there is a saved VM", "exists already" in seen
          and "the VM is saved" not in seen and (vm.directory / "saved/state").exists(), seen)

    say("== a restore that fails, with a journal for the VM")
    vm.record("StandardOutput=journal\nLogNamespace=tivisor-%i")
    text = (vm.settings / "vm.conf").read_text()
    vm.add("vm.conf", text.replace("--disk /var", "--read-only-disk /var"))
    code, seen = shell.run(documented(CONTINUE))
    check("the commands show the reason", code == 1 and "status=1/FAILURE" in seen
          and "hint: give the same --disk" in seen and "has not run" in seen, seen)
    vm.add("vm.conf", text)

    say("== the commands of docs/systemd.md, continued")
    good(CONTINUE, "the saved VM is back")
    code, seen = Shell("vm1", HOME).run(documented(REMOVE).replace("NAME <<", "vm1 <<"))
    check("a restored VM that runs is not removed", code == 1 and "still runs" in seen
          and (vm.directory / "disk.raw").exists() and (vm.settings / "vm.conf").exists(), seen)
    time.sleep(5)
    good(SAVE, "the VM is saved, and its service has ended")
    good(CONTINUE, "the saved VM is back")
    check("no data was deleted", places(vm) == ["old-TIME-restored"] * 2, places(vm))
    time.sleep(5)
    result = vm.command("power-button")
    check("tivisor power-button", result.returncode == 0, result.stderr)
    check("the service ends when the guest is off", wait_end(vm.restore) and vm.end() == GOOD,
          vm.end(), vm.why())
    check("a normal start after it", start(vm.unit).returncode == 0, vm.why())
    wait(lambda: "running" in vm.command("status").stdout, 60)
    good(SAVE, "the VM is saved, and its service has ended")
    code, seen = shell.run(documented(FROM_DISK))
    check("not without its name in the command", code == 1 and "there is no VM NAME" in seen
          and "saved" in places(vm), seen)
    code, seen = follow(vm, FROM_DISK)
    check(FROM_DISK, code == 0 and "old-" in seen, seen)
    check("a saved VM is given up", places(vm) == ["old-TIME-restored"] * 2 + ["old-TIME-saved"],
          places(vm))
    check("and the VM starts from its disk", start(vm.unit).returncode == 0, vm.why())
    good("sudo systemctl stop")
    remove_vm("vm1")
    must("systemctl", "stop", "systemd-journald@tivisor-vm1.socket",
         "systemd-journald-varlink@tivisor-vm1.socket", "systemd-journald@tivisor-vm1.service")
    check("the journal of the VM has the documented name", [
        path for place in ("/var/log/journal", "/run/log/journal")
        for path in Path(place).glob("*.tivisor-vm1")])
    must("fstrim", "/")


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
        return follow(block, UDEV, lambda text: text.replace("/dev/vdb", path))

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
    time.sleep(20)
    must("systemctl", "stop", block.unit)
    check("it ends normally", block.end() == GOOD, block.end(), block.why())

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
        time.sleep(2)
        must("systemctl", "stop", small.unit)
    small.record(f"StandardOutput=append:{small.log}")

    say("== the two units have the same settings")
    texts = []
    for name in ("tivisor@.service", "tivisor-restore@.service"):
        text = (SOURCE / name).read_text().split("[Service]")[1].split("[Install]")[0]
        text = text.replace("\\\n", "")
        lines = [line for line in text.splitlines() if line and line[0] not in "# "]
        texts.append([line for line in lines if not line.startswith("Exec")])
    check("the same, except for the commands", texts[0] == texts[1], texts)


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
    never = [block for block in commands() if not any(words in block for words in used)
             and "cargo build" not in block and "tivisor console" not in block]
    check("every block of commands was used, except for the build and the console", not never, *never)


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
    [install, restrictions, normal, limits, save_and_leave],
    [restore_fails],
    [restore, guide, others, links, wrong_place],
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
    # Before the tests, so that a crash of the VM does not repeat them.
    phase_file.write_text(str(phase + 1))
    if not os.path.exists("/dev/kvm"):
        check("this VM can run VMs: there is no /dev/kvm, so nothing was tested", False)
        must("systemctl", "poweroff")
        return
    if phase >= len(PHASES):
        check("the VM only restarts when a test does it", False)
    else:
        for part in PHASES[phase]:
            try:
                part()
            except Exception:
                check(part.__name__, False, traceback.format_exc())
        os.sync()
    if phase + 1 < len(PHASES):
        must("systemctl", "reboot")
    else:
        say(f"all tests have ended, {results()} failed")
        must("systemctl", "poweroff")


main()
