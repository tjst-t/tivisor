#!/usr/bin/python3
"""The tests of scripts/systemd-tests.sh. They run as root in its VM, which they change and restart.

Never run this anywhere else. It ends at once if the machine does not have the serial number that
scripts/systemd-tests.sh gives to its VM.
"""

import os
import re
import shutil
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


def documented(words):
    """The only block of commands with these words."""
    found = [block for block in commands() if words in block]
    assert len(found) == 1, (words, found)
    return found[0]


class Shell:
    """An interactive shell. It gets the commands of docs/systemd.md as if somebody pasted them, so it
    goes on after an error."""

    def __init__(self, name, directory="/"):
        # Without editing, it does not repeat the commands in its output.
        self.process = subprocess.Popen(
            ["bash", "--norc", "--noprofile", "--noediting", "-i"], cwd=directory, text=True,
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


def verdict(vm):
    """What the documented command tells about the last restore: the meaning in the table."""
    code, text = Shell(vm.name).run(documented("--property=ActiveState,"))
    values = dict(line.split("=", 1) for line in text.splitlines() if "=" in line)
    if code or set(values) != {"ActiveState", "Result", "ExecMainStatus"}:
        return text
    status = int(values["ExecMainStatus"])
    if values["ActiveState"] == "failed" and values["Result"] == "exit-code":
        if status in (1, 2):
            return "refused"
        if status == 0 or 200 <= status <= 243:
            return "not started"
    return "unknown"


def go_back(what, expected):
    """After a restore that has failed before the guest ran: the saved VM is complete under its
    second name only, nothing uses it, and it can get its first name again."""
    saved, restored = debian.directory / "saved", debian.directory / "restored"
    check(f"{what}: the documented command says: {expected}", verdict(debian) == expected,
          verdict(debian), show(debian.restore, "ActiveState", "Result", "ExecMainStatus"))
    check(f"{what}: it is complete in one place", not saved.exists()
          and sorted(os.listdir(restored)) == ["ram", "state"], os.listdir(debian.directory))
    check(f"{what}: no start", start(debian.unit).returncode != 0)
    check(f"{what}: no other restore", start(debian.restore).returncode != 0)
    check(f"{what}: this does not change the verdict", verdict(debian) == expected, verdict(debian))
    code, text = Shell("debian").run(documented("mv -T restored saved"))
    if expected == "unknown":
        check(f"{what}: the documented commands do not give it its old name",
              code == 1 and "perhaps run" in text and restored.exists(), text)
        # Only this test knows that the guest has not run.
        restored.rename(saved)
        return
    check(f"{what}: it has its old name", code == 0 and (saved / "state").exists(), text)
    # Otherwise, systemd refuses the sixth start within 10 seconds.
    must("systemctl", "reset-failed", debian.restore)


def restore_fails():
    still_saved("while the VM was saved")
    say("== a restore that fails before the guest runs")
    saved, restored = debian.directory / "saved", debian.directory / "restored"
    settings = debian.settings / "vm.conf"
    text = settings.read_text()
    debian.add("vm.conf", text.replace(f"--read-only-disk {VMS}/seed.iso", ""))
    start(debian.restore)
    wait_end(debian.restore)
    check("the wrong disks: exit code 1", debian.end() == "exit-code exited 1, failed",
          debian.end(), debian.why())
    go_back("exit code 1", "refused")
    debian.add("vm.conf", text.replace("--disk ", "--dsk "))
    start(debian.restore)
    wait_end(debian.restore)
    check("a wrong argument: exit code 2", debian.end() == "exit-code exited 2, failed",
          debian.end(), debian.why())
    go_back("exit code 2", "refused")
    os.chmod(TIVISOR, 0o644)
    result = start(debian.restore)
    os.chmod(TIVISOR, 0o755)
    check("TiVisor cannot be executed: failure", result.returncode != 0)
    check("the journal says so", "Failed to start tivisor-restore@debian.service" in
          journal(debian.restore), debian.why())
    go_back("exit code 203", "not started")
    debian.add("vm.conf", text)
    debian.add("zz-user.conf", "[Service]\nUser=nobody-has-this-name\n")
    result = start(debian.restore)
    check("the user does not exist: failure", result.returncode != 0)
    places = [path.name for path in (saved, restored) if (path / "state").exists()
              and (path / "ram").exists()]
    say(f"     the saved VM is in {places}")
    check("the saved VM is complete in one place", len(places) == 1)
    if places == ["restored"]:
        go_back("no such user", "not started")
    debian.remove("zz-user.conf")

    say("== the names cannot be stored")
    debian.add("zz-sync.conf", "[Service]\nExecStartPre=\nExecStartPre=+/usr/bin/mv -T "
               f"{saved} {restored}\nExecStartPre=+/bin/false\n")
    check("failure", start(debian.restore).returncode != 0)
    go_back("a failed sync", "not started")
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
    go_back("a crash", "unknown")
    debian.remove("zz-wait.conf")

    say("== restore")
    saved, restored = debian.directory / "saved", debian.directory / "restored"
    result = start(debian.restore)
    check("the restore starts", result.returncode == 0, result.stderr, debian.why())
    before = int((STATE / "size").read_text())
    boot = (STATE / "boot").read_text()
    check("the same guest continues",
          wait(lambda: f"GUEST {boot}" in debian.text()[before:], 60), debian.why())
    check("the restored VM has its limits", debian.number("memory.max", debian.restore) ==
          (1024 + 16 + 256) * MIB and (debian.group(debian.restore) / "cpu.max").read_text()
          == "200000 100000\n")
    check("the saved VM has another name", restored.exists() and not saved.exists())
    check("the guest has the network", ping())
    check("a normal start is refused", start(debian.unit).returncode != 0)
    check("a second restore does nothing", start(debian.restore).returncode == 0)
    check("the VM still runs", debian.runs_on() and Path(debian.api).exists())
    reset = debian.command("reset")
    check("reset", reset.returncode == 0, reset.stderr)
    check("another boot of the guest",
          wait(lambda: list(debian.counts())[-1] != boot, 400), debian.text()[-1000:])

    say("== save it again")
    boot = list(debian.counts())[-1]
    check("the guest runs", debian.runs_on(100))
    result = debian.save("--terminate")
    check("tivisor save --terminate", result.returncode == 0, result.stderr, debian.why())
    wait_end(debian.restore)
    result = start(debian.restore)
    check("refused, because the old one is still there", result.returncode != 0
          and (saved / "state").exists() and (restored / "state").exists(),
          os.listdir(debian.directory))
    code, text = Shell("debian").run(documented("mv -T restored saved"))
    check("the newer one is not replaced by the old one", code != 0 and "newer" in text
          and (saved / "state").exists() and (restored / "state").exists(), text)
    shutil.rmtree(restored)
    before = len(debian.text())
    result = start(debian.restore)
    check("the restore starts without the old one", result.returncode == 0, debian.why())
    check("the same guest continues",
          wait(lambda: f"GUEST {boot}" in debian.text()[before:], 60), debian.why())
    time.sleep(20)
    must("systemctl", "stop", debian.restore)
    check("systemctl stop turns the guest off", debian.end() == GOOD, debian.end(), debian.why())
    result = start(debian.restore)
    check("nothing is restored twice", result.returncode != 0)
    check("no saved VM is left", not saved.exists() and restored.exists())
    check("a normal start is refused until its data is deleted", start(debian.unit).returncode != 0)
    shutil.rmtree(restored)
    result = start(debian.unit)
    check("a normal start is possible again", result.returncode == 0, result.stderr)
    check("the guest runs", debian.runs_on(400), debian.why())
    must("systemctl", "stop", debian.unit)

    say("== a restored VM that is killed")
    small.log.write_text("")
    must("systemctl", "start", small.unit)
    wait(lambda: "GUEST filled" in small.text(), 200)
    result = small.save("--terminate")
    check("tivisor save --terminate", result.returncode == 0, result.stderr, small.why())
    wait_end(small.unit)
    # Both at once: only the restore may start.
    run("systemctl", "start", small.unit, small.restore)
    check("the restore wins", state(small.unit) == "inactive", small.why())
    check("the VM is restored",
          wait(lambda: "restored the saved VM" in journal(small.restore), 60), small.why())
    say(f"     peak {small.number('memory.peak', small.restore) // MIB} MiB")
    must("systemctl", "kill", "--signal=KILL", small.restore)
    wait_end(small.restore)
    check("the documented command does not say that the guest has not run",
          verdict(small) == "unknown", verdict(small))
    time.sleep(3)
    check("nothing starts it again", state(small.restore) == "failed")
    check("what was saved cannot be used again",
          not (small.directory / "saved").exists() and start(small.restore).returncode != 0)
    shutil.rmtree(small.directory / "restored")


def used(vm, unit):
    """What the VM needs in addition to its RAM, without the page cache."""
    file = re.search(r"(?m)^file (\d+)", (vm.group(unit) / "memory.stat").read_text())[1]
    return (vm.number("memory.current", unit) - int(file)) // MIB


def remove(name):
    """The documented command, with a name that somebody has written."""
    return Shell("").run(documented("userdel").replace("-- NAME <<", f"-- {name} <<"))


def remove_vm(name):
    code, text = Shell(name).run(documented("systemctl disable"))
    check(f"{name} is stopped", code == 0, text)
    code, text = Shell(name).run(documented("userdel"))
    check(f"{name} is not removed without its name in the command", code == 1
          and "nothing was deleted" in text, text)
    code, text = remove(name)
    left = [path for path in (VMS / name, UNITS / f"tivisor@{name}.service.d",
                              UNITS / f"tivisor-restore@{name}.service.d") if path.exists()]
    check(f"{name} is removed", code == 0 and f"the VM {name} is removed" in text and not left
          and run("id", f"tivisor-{name}").returncode != 0, text, left)


def guide():
    say("== the commands of docs/systemd.md")
    # Space for another disk.
    shutil.rmtree(debian.directory)
    must("fstrim", "/")
    home = Path("/root/tivisor")
    for source, target in (("tivisor", "target/release"), ("OVMF.fd", ".tmp/firmware"),
                           ("tivisor@.service", "examples/systemd"),
                           ("tivisor-restore@.service", "examples/systemd"),
                           ("vm.conf", "examples/systemd")):
        (home / target).mkdir(parents=True, exist_ok=True)
        shutil.copy(SOURCE / source, home / target)
        (UNITS / source).unlink(missing_ok=True)
    os.unlink(TIVISOR)
    disk = home / "disk.raw"
    must("dd", f"if={BLOCK}", f"of={disk}", "bs=1M", "conv=sparse", "status=none")
    must("dd", f"if={SOURCE}/partitions", f"of={disk}", "conv=notrunc", "status=none")
    # The build has happened before, the console needs a person, and others() has a block device. The
    # rest is for a restore that fails, see below.
    others = ("cargo", "console", "--name=$device", "ActiveState,", "mv -T restored saved",
              '-u "tivisor-restore@', "sudo ls", "/srv/large", "sudo mount", "systemctl disable", "userdel")
    # This is there twice, to stop a VM and to move it. remove_vm() has the same line.
    stop = 'sudo systemctl stop "tivisor@$name" "tivisor-restore@$name"\n'
    blocks = [block for block in commands()
              if block != stop and not any(word in block for word in others)]
    check("all other commands were found", len(commands()) == len(blocks) + len(others) + 2)
    vm = Vm("vm1")
    vm.log.write_text("")
    shell = Shell("", home)

    def follow(words, result=""):
        """Runs the next commands, which contain these words."""
        block = blocks.pop(0)
        code, text = shell.run(block)
        check(words, words in block and code == 0 and result in text and "error:" not in text,
              block, f"exit code {code}", text, vm.why())
        return block

    # A strict administrator. This must not close the directories for the user of the VM.
    shell.run("umask 077")
    follow("sudo install -m 755")
    # The name is not set yet.
    code, text = shell.run(blocks[1])
    check("no VM without a name", code == 1 and "the name of the VM is empty" in text, text)
    follow("name=vm1")
    setup = follow("useradd", "the VM vm1 is ready")

    def files():
        return [(path, os.stat(path).st_ino, os.stat(path).st_mtime_ns)
                for path in (vm.directory, vm.directory / "disk.raw", vm.settings / "vm.conf")]

    before = files()
    code, text = shell.run(setup)
    check("the setup does not change a VM that exists", code == 1 and "exists already" in text
          and files() == before, text)

    check("everybody can read the settings", (vm.settings / "vm.conf").stat().st_mode & 0o777 == 0o644)

    say("== a setup that fails")
    places = (VMS / "vm2", UNITS / "tivisor@vm2.service.d", UNITS / "tivisor-restore@vm2.service.d")
    code, text = Shell("vm2", "/srv").run(setup.replace("disk.raw <<", f"{disk} <<"))
    check("in another directory: nothing changes", code == 1 and "source of TiVisor" in text
          and not any(place.exists() for place in places), text)
    broken = Shell("vm2", home)
    # Too little for the disk.
    broken.run("ulimit -f 2000")
    code, text = broken.run(setup)
    check("it does not go on", code != 0 and "is not complete" in text and "ready" not in text, text)
    code, text = broken.run(setup)
    check("again: nothing changes", code == 1 and "before you delete anything" in text, text)
    check("no start", start("tivisor@vm2").returncode != 0
          and "Assertion failed" in journal("tivisor@vm2"), journal("tivisor@vm2"))
    remove_vm("vm2")

    say("== the commands of docs/systemd.md, continued")
    disk.unlink()
    vm.record(f"StandardOutput=append:{vm.log}")
    check("no restore before a save", "error: nothing was started" in shell.run(
        documented('sudo systemctl start "$unit"'))[1])
    code, seen = shell.run(documented("tivisor save"))
    check("no save before a start", re.search("error: tivisor save has ended with exit code [1-9]", seen)
          and "the VM is saved" not in seen and not (vm.directory / "saved").exists(), seen)
    follow("tivisor status", "State:")
    check("the guest runs", wait(lambda: "login:" in vm.text(), 400), vm.text()[-1000:])
    begin, journal_block = blocks[1:3]
    follow("tivisor save", "the VM is saved, and its service has ended")
    # No other wait here: that is the task of the commands.
    check("the VM has ended normally", vm.end() == GOOD, vm.end(), vm.why())
    code, seen = shell.run(documented("tivisor save"))
    check("another save tells that there is a saved VM", "exists already" in seen
          and "the VM is saved" not in seen and (vm.directory / "saved/state").exists(), seen)

    say("== a restore that fails, with a journal for the VM")
    vm.record("StandardOutput=journal\nLogNamespace=tivisor-%i")
    text = (vm.settings / "vm.conf").read_text()
    vm.add("vm.conf", text.replace("--disk /var", "--read-only-disk /var"))
    code, started = shell.run(begin)
    check("a new start", "nothing was started" not in started, started)

    def told(words):
        return wait(lambda: words in shell.run(journal_block)[1], 60)

    check("the journal shows the exit code", told("status=1/FAILURE"), shell.run(journal_block)[1])
    seen = shell.run(journal_block)[1]
    check("and the reason", "hint: give the same --disk" in seen, seen)
    check("the documented command says: refused", verdict(vm) == "refused", verdict(vm))
    code, seen = shell.run(documented('-u "tivisor-restore@'))
    check("the journal of all starts", "status=1/FAILURE" in seen and "hint: give" in seen, seen)
    vm.add("vm.conf", text)
    code, seen = shell.run(documented("mv -T restored saved"))
    check("the data has its old name", code == 0 and (vm.directory / "saved/state").exists(), seen)

    say("== the commands of docs/systemd.md, continued")
    follow('sudo systemctl start "$unit"')
    check("the journal says so", told("restored the saved VM"), shell.run(journal_block)[1])
    follow("INVOCATION_ID", "restored the saved VM")
    # The service is active, so systemd reports a success.
    code, seen = shell.run(begin)
    check("another restore does nothing, and says so", "error: nothing was started" in seen, seen)
    code, seen = shell.run(journal_block)
    check("and shows no old success", "restored the saved VM" not in seen, seen)
    code, seen = shell.run(documented("mv -T restored saved"))
    check("a VM that runs: its data does not get its old name", code == 1 and "still runs" in seen
          and (vm.directory / "restored/state").exists(), seen)
    delete = follow("sudo rm -r")
    check("no other commands", not blocks, *blocks)
    time.sleep(5)
    code, seen = shell.run(documented("tivisor save"))
    check("a restored VM is saved", code == 0 and "its service has ended" in seen, seen, vm.why())
    code, seen = shell.run(begin)
    check("and restored right after it", "error:" not in seen and told("restored the saved VM"), seen,
          vm.why())
    check("and the old data is deleted", shell.run(delete)[0] == 0
          and sorted(os.listdir(vm.directory)) == ["disk.raw", "vm"], os.listdir(vm.directory))
    time.sleep(5)
    code, seen = remove("vm1")
    check("a restored VM that runs is not removed", code == 1 and "still runs" in seen
          and (vm.directory / "disk.raw").exists() and (vm.settings / "vm.conf").exists(), seen)
    result = vm.command("power-button")
    check("tivisor power-button", result.returncode == 0, result.stderr)
    check("the service ends when the guest is off", wait_end(vm.restore) and vm.end() == GOOD,
          vm.end(), vm.why())
    check("a normal start after it", start(vm.unit).returncode == 0, vm.why())
    # The commands also stop it.
    remove_vm("vm1")
    must("systemctl", "stop", "systemd-journald@tivisor-vm1.socket",
         "systemd-journald-varlink@tivisor-vm1.socket", "systemd-journald@tivisor-vm1.service")
    check("the journal of the VM has the documented name", [
        path for place in ("/var/log/journal", "/run/log/journal")
        for path in Path(place).glob("*.tivisor-vm1")])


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
    code, text = Shell("block").run(documented("--name=$device").replace("/dev/vdb", os.path.realpath(BLOCK)))
    check("the documented rule for udev", code == 0 and "number is: guest-disk\n" in text
          and " tivisor-block " in text.splitlines()[-1], text)
    parts = [path for path in Path("/dev").glob(Path(os.path.realpath(BLOCK)).name + "?*")]
    check("the partitions still belong to root", parts and all(path.stat().st_uid == 0 for path in parts),
          parts)
    rules = Path("/etc/udev/rules.d/99-tivisor.rules")
    before = rules.read_text()
    code, text = Shell("block").run(documented("--name=$device").replace("/dev/vdb", str(parts[0])))
    check("no rule for a partition", "the type is: partition" in text and rules.read_text() == before, text)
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

    large = Path("/var/large")
    place = large / small.name
    large.mkdir()
    # Here, /srv is the read-only disk with the files of the tests.
    move = documented("/srv/large").replace("/srv/large", str(large))
    must("systemctl", "start", small.unit)
    code, text = Shell(small.name).run(move)
    check("a VM that runs is not moved", code == 1 and "still runs" in text and not place.exists(), text)
    must("systemctl", "stop", small.unit)
    code, text = Shell(small.name).run(move)
    check("no move if the other file system is not mounted", code == 1 and "Is it mounted?" in text
          and not place.exists(), text)
    must("truncate", "-s", "2500M", "/var/large.img")
    must("mkfs.ext4", "-q", "/var/large.img")
    must("mount", "-o", "loop,discard", "/var/large.img", str(large))
    # Such a file is easy to create with an editor.
    fstab = Path("/etc/fstab")
    fstab.write_text(fstab.read_text().rstrip("\n"))
    lines = fstab.read_text().splitlines()
    code, text = Shell(small.name).run(move)
    check("the other lines of fstab are as before", fstab.read_text().splitlines()[:len(lines)] == lines,
          fstab.read_text())
    check("the files are moved", code == 0 and "are in /var/large/small now" in text
          and place.owner() == small.user and (place / "vm").exists() and is_mounted(small.directory),
          text)
    code, text = Shell(small.name).run(move)
    check("again: nothing changes", code == 1 and "nothing was changed" in text, text)
    must("umount", str(small.directory))
    small.log.write_text("")
    check("the VM starts from there", start(small.unit).returncode == 0
          and is_mounted(small.directory), small.why())
    wait(lambda: "GUEST filled" in small.text(), 200)
    code, text = Shell(small.name).run(documented("tivisor save"))
    check("it is saved there", code == 0 and "its service has ended" in text
          and (place / "saved/state").exists(), text)
    must("umount", str(small.directory))
    check("it is mounted before the check for a saved VM", start(small.unit).returncode != 0
          and saved.exists(), small.why())
    must("umount", str(small.directory))

    # The commands of the page find this one first.
    broken = Path("/usr/local/sbin/mount")
    broken.write_text("#!/bin/sh\nexit 1\n")
    broken.chmod(0o755)
    code, text = Shell(block.name).run(move)
    broken.unlink()
    check("a move that fails", code == 1 and "not finished" in text and (VMS / "block.old/vm").exists()
          and not (block.directory / "vm").exists(), text)
    check("no start after it", start(block.unit).returncode != 0 or is_mounted(block.directory),
          block.why())
    run("systemctl", "stop", block.unit)
    run("umount", str(block.directory))
    code, text = Shell(block.name).run(documented("sudo mount"))
    check("it can be finished", code == 0 and "vm\n" in text and is_mounted(block.directory), text)
    must("umount", str(block.directory))

    must("umount", str(large))
    check("no start if the other file system is not mounted", start(small.unit).returncode != 0,
          small.why())

    # Without its files, this VM could start: its disk is a block device.
    check("the same with a block device", start(block.unit).returncode != 0, block.why())
    say(f"     systemd has mounted an empty directory: {is_mounted(block.directory)}")
    run("systemctl", "stop", block.unit)
    if is_mounted(block.directory):
        code, text = remove(block.name)
        check("a mounted directory is not deleted", code == 1 and "still mounted" in text
              and block.settings.exists(), text)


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
