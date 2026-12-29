#!/usr/bin/env python3
"""Measures the disks and network interfaces of `tivisor run`. Only for measurements, not a test.

Build first:
    cargo build --release --bin tivisor
    cargo rustc -p tivisor --release --example io_load -- -C target-feature=+crt-static

Then:
    scripts/measure-io.py disk DIRECTORY [options]   the disks are files in there
    scripts/measure-io.py host DIRECTORY [options]   the same loads without a VM
    scripts/measure-io.py nic                        needs tap0, see tests/tap.rs
    scripts/tap-tests.sh --measure ...               a VM with two interfaces

Each measurement adds one line of JSON to the file of `--output`: the numbers of the load, the CPU
time and the context switches of each kind of thread, and how busy the host was with other things.
That includes the threads and interrupts of the kernel that do the I/O of the VM.

The depth of a load is the number of requests of the guest. A disk of the VMM passes only as many of
them to the host at the same time as it has threads for I/O (`--io-threads`, D-36), and the rest
waits in the queue. That time is a part of the latency.
"""

import argparse
import hashlib
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import threading
import time

ROOT = pathlib.Path(__file__).resolve().parent.parent
RELEASE = ROOT / "target/release"
LOAD = RELEASE / "examples/io_load"
MIB = 1 << 20

# Direction, pattern, block, depth, jobs.
DISK_LOADS = [
    (direction, "random", 4096, depth, min(depth, 4))
    for direction in ("read", "write")
    for depth in (1, 8, 32, 128)
] + [(direction, "sequential", 131072, 32, 4) for direction in ("read", "write")]
# Kind, size, streams.
NET_LOADS = [
    ("rtt", 1, 1),
    ("tcp-up", 65536, 1),
    ("tcp-up", 65536, 4),
    ("tcp-down", 65536, 1),
    ("tcp-down", 65536, 4),
    ("udp-up", 64, 1),
    ("udp-down", 64, 1),
]
# Of a VM with two interfaces: the number of those in use, kind, size, streams.
TWO_NICS_LOADS = [
    (1, "tcp-up", 65536, 2),
    (1, "tcp-down", 65536, 2),
    (2, "tcp-up", 65536, 2),
    (2, "tcp-down", 65536, 2),
    (2, "tcp-up", 65536, 8),
    (2, "tcp-down", 65536, 8),
]


def entry(name, mode, content):
    """A file or a directory in the format of an initramfs."""
    name = name.encode() + b"\0"
    fields = [0, mode, 0, 0, 1, 0, len(content), 0, 0, 0, 0, len(name), 0]
    head = b"070701" + b"".join(b"%08x" % field for field in fields) + name
    pad = lambda data: data + bytes(-len(data) % 4)
    return pad(head) + pad(content)


def initramfs(plan):
    text = "".join(line + "\n" for line in plan).encode()
    parts = [entry("init", 0o100755, LOAD.read_bytes()), entry("plan", 0o100644, text)]
    return b"".join(parts) + entry("TRAILER!!!", 0, b"")


def threads(pid):
    """The CPU time and the context switches of the threads with each name."""
    result = {}
    for task in pathlib.Path(f"/proc/{pid}/task").iterdir():
        try:
            name = (task / "comm").read_text().strip()
            nanoseconds = int((task / "schedstat").read_text().split()[0])
            status = (task / "status").read_text()
        except (FileNotFoundError, ProcessLookupError):
            continue
        switches = [int(l.split()[1]) for l in status.splitlines() if "ctxt_switches" in l]
        old = result.get(name, (0, 0, 0))
        result[name] = tuple(a + b for a, b in zip(old, (nanoseconds, switches[0], 1)))
    return result


def total(pid):
    """The CPU time of a process in seconds, also of threads that have ended."""
    fields = pathlib.Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")


def busy():
    """The time that all CPUs of the host were busy, in seconds."""
    fields = [int(f) for f in pathlib.Path("/proc/stat").read_text().split("\n")[0].split()[1:]]
    return (sum(fields[:8]) - fields[3] - fields[4]) / os.sysconf("SC_CLK_TCK")


def snapshot(pid, server):
    return time.monotonic(), threads(pid), busy(), total(pid), total(server) if server else 0


def compare(before, after):
    seconds = after[0] - before[0]
    result = {"seconds": round(seconds, 4), "threads": {}}
    for name, (nanoseconds, switches, count) in after[1].items():
        old = before[1].get(name, (0, 0, 0))
        if count < old[2]:
            # The time of those that have ended is only in the total.
            continue
        cpus = (nanoseconds - old[0]) / 1e9 / seconds
        result["threads"][name] = {
            "cpus": round(cpus, 3),
            "waits_s": round((switches - old[1]) / seconds),
            "count": count,
        }
    busy_cpus, own, server = ((after[i] - before[i]) / seconds for i in (2, 3, 4))
    result["total_cpus"] = round(own, 2)
    result["server_cpus"] = round(server, 2)
    result["other_cpus"] = round(busy_cpus - own - server, 1)
    result["load"] = os.getloadavg()[0]
    return result


def parse(line):
    words = line.split()
    values = dict(word.split("=") for word in words if "=" in word)
    result = {key: float(value) for key, value in values.items()}
    return " ".join(word for word in words[1:] if "=" not in word), result


class Results:
    def __init__(self, path, label, program):
        self.file = open(path, "a", encoding="utf-8") if path else None
        self.label = label
        # So that nobody mistakes the numbers of an old program for new ones.
        self.build = {
            path.name: hashlib.sha256(path.read_bytes()).hexdigest()[:12]
            for path in (pathlib.Path(program), LOAD)
        }

    def follow(self, process, wanted, most, server=None):
        """Reads the output of the load, and adds the results. Always ends the process, and at the
        latest after `most` seconds."""
        timer = threading.Timer(most, process.kill)
        timer.start()
        try:
            self.read(process, wanted, server)
        finally:
            timer.cancel()
            process.kill()
            process.wait()

    def read(self, process, wanted, server):
        before = usage = None
        interface = {}
        text = []
        count = 0
        for line in process.stdout:
            line = line.decode(errors="replace").strip()
            text.append(line)
            if line == "READY" and "READY" in text[:-1]:
                sys.exit("\n".join(text) + "\nerror: the guest has started again")
            if line == "BEGIN":
                before = snapshot(process.pid, server and server.pid)
                usage, interface = None, {}
            elif line == "END":
                usage = compare(before, snapshot(process.pid, server and server.pid))
            elif line.startswith("INTERFACE "):
                interface = parse(line)[1]
            elif line.startswith("RESULT "):
                name, values = parse(line)
                if name == "failed":
                    sys.exit("\n".join(text))
                if usage is None:
                    sys.exit("\n".join(text) + "\nerror: BEGIN or END is missing")
                record = {"label": self.label, "load": name, **values, **interface, "usage": usage}
                record |= {"time": time.strftime("%Y-%m-%dT%H:%M:%S%z"), "build": self.build}
                self.add(record)
                count += 1
        code = process.wait()
        if count != wanted or code != 0:
            sys.exit("\n".join(text) + f"\nerror: {count} of {wanted} results, exit code {code}")

    def add(self, record):
        if self.file:
            self.file.write(json.dumps(record) + "\n")
            self.file.flush()
        rates = ("iops", "mb_s", "mbit_s", "datagrams_s", "rate", "p50_us", "p99_us")
        numbers = " ".join(f"{key}={record[key]:.0f}" for key in rates if key in record)
        usage = record["usage"]
        cpus = [f"{n}={t['cpus']:.2f}" for n, t in usage["threads"].items() if t["cpus"] >= 0.005]
        print(
            f"{record['label']}: {record['load']}: {numbers}"
            f" | total={usage['total_cpus']} {' '.join(cpus)}"
            f" | others={usage['other_cpus']}",
            flush=True,
        )


def on_cpus(arguments):
    """For the start of a program."""
    if not arguments.cpus:
        return None
    first, last = map(int, arguments.cpus.split("-"))
    return lambda: os.sched_setaffinity(0, range(first, last + 1))


def longest(arguments, count):
    """More than the time that this number of measurements needs."""
    return 120 + count * (arguments.seconds + 5)


def run_vm(arguments, results, plan, devices, server=None):
    with tempfile.TemporaryDirectory(dir=arguments.work) as directory:
        archive = pathlib.Path(directory) / "initramfs"
        archive.write_bytes(initramfs(plan))
        kernel = ROOT / ".tmp/test-kernel/vmlinuz"
        command = [arguments.program, "run", f"--cpus={arguments.vcpus}", "--memory-mib=2048"]
        command += ["--kernel", kernel, "--initramfs", archive]
        command += ["--cmdline", "console=ttyS0 panic=-1 loglevel=4", *devices]
        with open(os.path.join(directory, "messages"), "w+b") as messages:
            process = subprocess.Popen(
                command,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=messages,
                preexec_fn=on_cpus(arguments),
            )
            try:
                results.follow(process, len(plan), longest(arguments, len(plan)), server)
            finally:
                messages.seek(0)
                sys.stderr.write(messages.read().decode(errors="replace"))


def loads(arguments):
    # Each disk needs the same number of jobs.
    chosen = [load for load in DISK_LOADS if load[4] % arguments.disks == 0]
    if arguments.only:
        chosen = [tuple(text.split(",")) for text in arguments.only]
    if not chosen:
        sys.exit("error: there is no load for this number of disks")
    return chosen


def files(arguments, directory):
    """Disks with random content, so that nothing in them is a hole."""
    paths = []
    for index in range(arguments.disks):
        path = pathlib.Path(directory) / f"disk-{index}"
        with open(path, "wb") as file:
            for _ in range(arguments.size_mib // 16):
                file.write(os.urandom(16 * MIB))
            file.flush()
            os.fsync(file.fileno())
            os.posix_fadvise(file.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
        paths.append(path)
    return paths


def disk_command(load, paths, seconds, engine):
    words = ["disk", ",".join(map(str, paths)), *load, seconds, engine]
    return " ".join(map(str, words))


def measure_disks(arguments, results):
    with tempfile.TemporaryDirectory(dir=arguments.directory) as directory:
        paths = files(arguments, directory)
        engine = arguments.engine
        if arguments.kind == "disk":
            devices = [word for path in paths for word in ("--disk", path)]
            if arguments.io_threads:
                options = f"io-threads={arguments.io_threads}"
                devices = [f"--disk-with={options},file={path}" for path in paths]
            names = [f"/dev/vd{chr(ord('a') + index)}" for index in range(len(paths))]
            if arguments.beside:
                *others, last = names
                other = arguments.beside.split(",")
                other = disk_command(other, others, arguments.seconds + 3, engine)
                plan = [
                    prefix + disk_command(load, [last], arguments.seconds, engine)
                    for load in loads(arguments)
                    for prefix in ("", f"beside {other} -- ")
                ]
                run_vm(arguments, results, plan * arguments.repeat, devices)
                return
            plan = [
                disk_command(load, names, arguments.seconds, engine)
                for _ in range(arguments.repeat)
                for load in loads(arguments)
            ]
            run_vm(arguments, results, plan, devices)
            return
        for _ in range(arguments.repeat):
            for load in loads(arguments):
                command = disk_command(load, paths, arguments.seconds, engine).split()
                process = subprocess.Popen(
                    [LOAD, *command], stdout=subprocess.PIPE, preexec_fn=on_cpus(arguments)
                )
                results.follow(process, 1, longest(arguments, 1))


def measure_nic(arguments, results):
    if arguments.nics == 2:
        return measure_two_nics(arguments, results)
    address = "10.0.0.1:5001"
    server = subprocess.Popen(
        [LOAD, "serve", address], stdout=subprocess.PIPE, preexec_fn=on_cpus(arguments)
    )
    try:
        if server.stdout.readline() != b"SERVING\n":
            sys.exit("error: the server has not started")
        plan = [
            f"net {address} {kind} {size} {streams} {arguments.seconds}"
            for _ in range(arguments.repeat)
            for kind, size, streams in NET_LOADS
        ]
        # The host alone, over its loopback interface.
        alone = Results(None, "host", arguments.program)
        alone.file = results.file
        for line in plan[: len(NET_LOADS)]:
            process = subprocess.Popen(
                [LOAD, *line.split()], stdout=subprocess.PIPE, preexec_fn=on_cpus(arguments)
            )
            alone.follow(process, 1, longest(arguments, 1), server)
        run_vm(arguments, results, plan, ["--nic", "tap0,52:54:00:01:02:03"], server)
    finally:
        server.kill()
        server.wait()


def measure_two_nics(arguments, results):
    addresses = ["10.0.0.1:5001", "10.0.1.1:5001"]
    server = subprocess.Popen(
        [LOAD, "serve", "0.0.0.0:5001"], stdout=subprocess.PIPE, preexec_fn=on_cpus(arguments)
    )
    try:
        if server.stdout.readline() != b"SERVING\n":
            sys.exit("error: the server has not started")
        seconds = arguments.seconds
        plan = [
            f"net {','.join(addresses[:count])} {kind} {size} {streams} {seconds}"
            for count, kind, size, streams in TWO_NICS_LOADS
        ]
        # How long the other interface has to wait.
        rtt = f"net {addresses[1]} rtt 1 1 {seconds}"
        plan += [rtt, f"beside net {addresses[0]} tcp-down 65536 1 {seconds + 3} -- {rtt}"]
        for only in arguments.only or []:
            plan = [load for load in plan if only in load]
        if not plan:
            sys.exit("error: no load has the text of --only")
        devices = ["--nic", "tap0,52:54:00:01:02:03", "--nic", "tap5,52:54:00:01:02:04"]
        run_vm(arguments, results, plan * arguments.repeat, devices, server)
    finally:
        server.kill()
        server.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("kind", choices=["disk", "host", "nic"])
    parser.add_argument("directory", nargs="?")
    parser.add_argument("--output")
    parser.add_argument("--label", default="now")
    parser.add_argument("--program", default=RELEASE / "tivisor")
    parser.add_argument("--work", help="for the initramfs")
    parser.add_argument("--seconds", type=float, default=10)
    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument("--disks", type=int, default=1)
    parser.add_argument("--nics", type=int, choices=[1, 2], default=1)
    parser.add_argument("--beside", help="read,random,4096,128,4 on all disks but the last, and `--only` there")
    parser.add_argument("--io-threads", type=int, help="for each disk, 8 without this")
    parser.add_argument("--size-mib", type=int, default=1024)
    parser.add_argument("--vcpus", type=int, default=4)
    parser.add_argument("--cpus", help="such as 18-26: all threads run only there")
    parser.add_argument("--engine", choices=["aio", "sync"], default="aio")
    parser.add_argument("--only", action="append", help="read,random,4096,32,4; with two interfaces, a part of the load")
    arguments = parser.parse_args()
    results = Results(arguments.output, arguments.label, arguments.program)
    if arguments.kind == "nic":
        measure_nic(arguments, results)
    elif arguments.directory:
        measure_disks(arguments, results)
    else:
        parser.error("a directory is needed")


if __name__ == "__main__":
    main()
