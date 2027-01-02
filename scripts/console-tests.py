#!/usr/bin/env python3
"""Uses Ubuntu only through its serial port, as a person at `tivisor console` would.

It starts the cloud image of scripts/try-ubuntu.sh with UEFI, and then uses the login, the shell,
editors, the menu of the boot loader and that of the firmware. The console runs in tmux, which
draws the screen, so this checks what a person sees. `cargo test` does not include this, because it
downloads 600 MB (only once) and takes about 7 minutes.

    cargo build --release && scripts/build-firmware.sh
    scripts/console-tests.py [--keep] [PART...]

Without parts, it runs all of them. --keep leaves the VM and tmux running at the end, and says how
to connect. It needs tmux and what `scripts/try-ubuntu.sh start` needs, but no network interface
and no sudo. The VM is in a new directory in $TMPDIR or /tmp, and uses up to 4 GiB there.
"""

import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TIVISOR = ROOT + "/target/release/tivisor"
FIRMWARE = ROOT + "/.tmp/firmware/OVMF.fd"
PROMPT = r"ubuntu@try-ubuntu:\S*\$ *$"
ROOT_PROMPT = r"root@\S+:\S*# *$"
# On a slow host, the last message of cloud-init comes after the prompt, on the same line. The guest
# still waits for the name.
LOGIN = (r"console-password\n(.*\n)*try-ubuntu login: *"
         r"(\[[ \d.]+\] cloud-init.* finished at .*(\n.*)?)?$")
MENU = r"\*Ubuntu +│(.|\n)*Use the"


class Failed(Exception):
    pass


class Console:
    """A VM, and a tmux with a shell in which `tivisor console` runs."""

    def __init__(self, directory, disks):
        self.directory = directory
        self.api = directory + "/api/socket"
        self.disks = disks
        self.moves = 0
        self.log = directory + "/serial.log"
        self.messages = directory + "/messages.log"
        self.password = None
        os.mkdir(directory + "/api", 0o700)
        with open(self.log, "wb") as output, open(self.messages, "wb") as errors:
            self.vm = subprocess.Popen(
                [TIVISOR, "run", "--firmware", FIRMWARE, "--api", self.api]
                + ["--cpus", "2", "--memory-mib", "2048"]
                + disks,
                stdin=subprocess.DEVNULL,
                stdout=output,
                stderr=errors,
                start_new_session=True,
            )
        self.commands = 0
        try:
            # Larger than what the guest assumes. Without the profile of the user, so the prompt is
            # known.
            self.tmux("-f", "/dev/null", "new-session", "-d", "-x", "100", "-y", "40")
            self.tmux("set-option", "-g", "escape-time", "0")
            self.tmux("respawn-pane", "-k", "env PS1='HOST> ' bash --norc --noprofile")
            # All that the pane gets. The screen can lose a message at once.
            self.pane = directory + "/pane.log"
            self.tmux("pipe-pane", f"cat >>'{self.pane}'")
            self.wait(r"HOST>$")
            self.wait_for_api()
        except BaseException:
            self.end()
            raise

    def wait_for_api(self):
        """The socket exists before it accepts connections, so this asks instead of looking for it."""
        def answers():
            expect(self.vm.poll() is None, "the VM has not started")
            return subprocess.run([TIVISOR, "status", "--api", self.api], capture_output=True,
                                  check=False).returncode == 0
        until(answers, "answer of the API")

    def tmux(self, *arguments, data=None):
        environment = {k: v for k, v in os.environ.items() if k != "TMUX"}
        environment["LC_ALL"] = "C.UTF-8"
        result = subprocess.run(
            ["tmux", "-S", self.directory + "/tmux", *arguments],
            input=data, capture_output=True, env=environment, check=False,
        )
        if result.returncode != 0:
            # Not the arguments, which can be a password.
            raise Failed(f"tmux {arguments[0]}: {result.stderr.decode()}")
        return result.stdout.decode()

    def screen(self):
        lines = self.tmux("capture-pane", "-p").split("\n")
        return "\n".join(line.rstrip() for line in lines).rstrip("\n")

    def wait(self, pattern, seconds=120):
        """Waits until the screen contains the pattern, and returns the screen. The time is only for a test
        that fails, so a slow host needs no other one."""
        return until(lambda: None if not re.search(pattern, screen := self.screen()) else screen,
                     repr(pattern), seconds)

    def wait_until_still(self, pattern):
        """The same for the firmware. It draws its pages in parts, and nothing tells that it has ended, so
        this waits until nothing has changed for a second, not even a color."""
        def still():
            before = self.tmux("capture-pane", "-p", "-e")
            time.sleep(1)
            return re.search(pattern, self.screen()) and before == self.tmux("capture-pane", "-p", "-e")
        until(still, f"{pattern!r} on a screen that does not change")

    def escape(self):
        """Ends the insert mode of vim. Until vim has done that, it takes the next key as a part of this one."""
        self.wait("-- INSERT --")
        self.keys("Escape")
        until(lambda: "-- INSERT --" not in self.screen(), "end of the insert mode")

    def keys(self, *names):
        """Presses keys with the names of tmux, one after the other. The short time between them is only
        so that they come one by one, as from a person. No test needs it to be long enough for something."""
        for name in names:
            self.tmux("send-keys", name)
            time.sleep(0.05)

    def type(self, text):
        # Not as an argument, which other users of the host could see.
        self.tmux("load-buffer", "-b", "typed", "-", data=text.encode())
        self.tmux("paste-buffer", "-d", "-r", "-b", "typed")

    def run(self, command, seconds=120, prompt=PROMPT):
        """Runs a command in the guest, and returns the screen with its output."""
        # The prompt before the command looks like the one after it, so this waits for a number
        # that only the output has. `clear` removes the command.
        self.commands += 1
        self.type(f"clear; {command}; echo END''-{self.commands}")
        self.keys("Enter")
        end = rf"(^|\n)END-{self.commands}\n"
        screen = self.wait(end + "(.|\\n)*" + prompt, seconds)
        return re.sub(end, r"\1", screen)

    def connect(self):
        before = self.connections()
        self.type(f"clear; {TIVISOR} console --api {self.api}; echo LEFT $?")
        self.keys("Enter")
        # Not on the screen, where the last output of the guest often replaces it at once.
        until(lambda: self.connections() > before, "connection of tivisor console")

    def connections(self):
        """How often `tivisor console` has said that it is connected."""
        with open(self.pane, "rb") as file:
            return file.read().count(b"connected to the serial port")

    def leave(self):
        self.keys("C-]", "q")
        return self.wait(r"LEFT 0\nHOST>")

    def output(self):
        """All that the guest has printed, also while no console was connected."""
        with open(self.log, encoding="utf-8", errors="replace") as file:
            return file.read()

    def login(self, seconds=120, prompt=LOGIN):
        self.wait(prompt, seconds)
        self.type("ubuntu")
        self.keys("Enter")
        self.wait(r"Password: *$")
        self.type(self.password)
        self.keys("Enter")
        self.wait(PROMPT, 300)
        # The guest assumes 80x24. The help of the console shows the command for the right size.
        self.keys("C-]", "?")
        size = re.search(r"stty rows \d+ cols \d+", self.wait(r"stty rows \d+ cols \d+"))[0]
        self.run(size)
        expect("40 100" in self.run("stty size"), "wrong size")

    def command(self, name):
        subprocess.run([TIVISOR, name, "--api", self.api], check=True, stdout=subprocess.DEVNULL)

    def restores(self):
        with open(self.messages, encoding="utf-8") as file:
            return file.read().count("tivisor: restored the saved VM")

    def move(self):
        """Saves the VM, and continues it in a new process, which gets no image of the firmware."""
        self.keys("C-]", "q")
        # The rest of a menu can be on the same lines.
        self.wait(r"\nLEFT 0.*\nHOST>")
        saved = f"{self.directory}/saved-{self.moves}"
        self.moves += 1
        subprocess.run([TIVISOR, "save", "--api", self.api, saved, "--terminate"],
                       check=True, stdout=subprocess.DEVNULL, timeout=120)
        expect(self.vm.wait(300) == 0, "wrong exit code of the saved VM")
        with open(self.log, "ab") as output, open(self.messages, "ab") as errors:
            self.vm = subprocess.Popen(
                [TIVISOR, "restore", saved, "--api", self.api] + self.disks,
                stdin=subprocess.DEVNULL,
                stdout=output,
                stderr=errors,
                start_new_session=True,
            )
        def is_restored():
            expect(self.vm.poll() is None, "the VM is not restored")
            return self.restores() >= self.moves
        # The API answers earlier, while the VM still reads the files.
        until(is_restored, "message about the restore")
        # Each one needs as much space as the RAM.
        shutil.rmtree(saved)
        self.connect()

    def menu(self, how):
        """Restarts the VM, and stops at the menu of the boot loader."""
        how()
        self.wait(MENU, 300)
        # Any key stops the countdown. When the menu shows the effect of both, it has done that.
        self.keys("Down")
        self.wait(r"\*Advanced options")
        self.keys("Up")
        expect("executed automatically" not in self.wait(MENU), "the countdown goes on")

    def end(self):
        self.vm.kill()
        self.vm.wait()
        try:
            self.tmux("kill-server")
        except Failed:
            pass  # It has already ended.


def expect(condition, message):
    if not condition:
        raise Failed(message)


def until(condition, what, seconds=120):
    """Waits until the condition is true, and returns what it has returned."""
    end = time.monotonic() + seconds
    while not (result := condition()):
        expect(time.monotonic() < end, f"no {what} within {seconds} seconds")
        time.sleep(0.1)
    return result


def first_login(vm):
    vm.connect()
    vm.login(300)
    screen = vm.run("sudo cloud-init status --wait >/dev/null; echo CODE $?", 300)
    expect("CODE 0" in screen, "cloud-init failed")
    # try-ubuntu.sh has already changed the menu, before `update-grub` below.
    screen = vm.run("sudo grep -E '^ *set timeout(_style)?=' /boot/grub/grub.cfg | sort | uniq -c")
    expect(re.search(r"set timeout=5\n", screen) and "=0" not in screen, "the menu does not wait")
    screen = vm.run("sudo mkdir -p /run/sshd; sudo sshd -T | grep -i ^passwordauth")
    expect("passwordauthentication no" in screen, "SSH accepts passwords")
    expect("ubuntu P" in vm.run("sudo passwd -S ubuntu"), "there is no password")
    # The second kernel for the part `older_kernel` is a copy, because there is no network.
    vm.run("cd /boot; for f in vmlinuz initrd.img; do"
           " sudo cp $f-$(uname -r) $f-6.8.0-100-generic; done; cd", 300)
    expect("DONE 0" in vm.run("sudo update-grub >/dev/null 2>&1; echo DONE $?; sync", 300),
           "update-grub failed")


def shell(vm):
    vm.type("echo abXd")
    vm.keys("Left", "BSpace")
    vm.type("c")
    vm.keys("Enter")
    vm.wait(r"\nabcd\n")
    vm.keys("Up", "Up", "Down", "Home")
    vm.type("true && ")
    vm.keys("End")
    vm.type("e")
    vm.keys("Enter")
    vm.wait(r"true && echo abcde\nabcde\n")
    # Ctrl+C and Ctrl+Z belong to the guest. This program says when it has the terminal. Before that, bash
    # would ignore them. The quotes are for the difference between the command and its output.
    vm.type("""sh -c 'trap "echo BA""CK" CONT; echo G""O; while :; do sleep 1; done'""")
    vm.keys("Enter")
    vm.wait(r"\nGO$")
    vm.keys("C-z")
    vm.wait(r"Stopped +sh -c")
    vm.type("fg")
    vm.keys("Enter")
    vm.wait(r"\nBACK$")
    vm.keys("C-c")
    vm.wait(r"\^C\n" + PROMPT)
    vm.type("clear; echo '日本語 ┌─┐ é'")
    vm.keys("BSpace")
    vm.type("ü'")
    vm.keys("Enter")
    vm.wait(r"\n?日本語 ┌─┐ é?ü?")
    expect("日本語 ┌─┐ éü" in vm.run("echo '日本語 ┌─┐ éü'"), "wrong text")
    # The lines of the alternative character set (SO and SI).
    # tmux shows them as letters between SO and SI, too.
    vm.run(r"printf '\033)0\016lqqk\017日本\n'")
    expect("\x0elqqk\x0f日本" in vm.tmux("capture-pane", "-p", "-e"), "wrong lines")


def editors(vm):
    # This service writes a line of spaces to the console when it ends, 30 seconds after the start.
    vm.run("while systemctl -q is-active systemd-fsckd; do sleep 1; done", 300)
    # The guest assumes a VT220, without the keys Home and End.
    vm.type("vim file.txt")
    vm.keys("Enter")
    vm.wait(r"file.txt.*\[New\]")
    vm.keys("i")
    vm.type("first line")
    vm.keys("Enter")
    vm.type("二行目X")
    vm.keys("BSpace", "Up")
    vm.escape()
    vm.type("IThe ")
    vm.escape()
    vm.keys("Down")
    vm.type("A ok")
    vm.escape()
    vm.wait(r"^The first line\n二行目 ok\n~")
    vm.type(":wq")
    vm.keys("Enter")
    vm.wait(PROMPT)
    expect(re.match(r"The first line\n二行目 ok\n", vm.run("cat file.txt")), "wrong file")

    # With the right name of the terminal, there are also colors, Home and End.
    vm.type("export TERM=xterm-256color; vim file.txt")
    vm.keys("Enter")
    vm.wait(r"^The first line\n二行目 ok\n~")
    vm.type("ggA.")
    vm.keys("Home")
    vm.type("- ")
    vm.keys("End")
    vm.type("!")
    vm.escape()
    vm.wait(r"^- The first line\.!\n二行目 ok\n~")
    vm.type(":q!")
    vm.keys("Enter")
    vm.wait(PROMPT)

    vm.type("clear; seq 1000 | less")
    vm.keys("Enter")
    vm.wait(r"^1\n2\n(.|\n)*\n:$")
    vm.keys("Down", "Down", "Space")
    vm.type("/777")
    vm.keys("Enter")
    vm.wait(r"^777\n778\n")
    vm.keys("q")
    vm.wait(PROMPT)

    vm.type("top")
    vm.keys("Enter")
    vm.wait(r"^top - .*\nTasks:(.|\n)* PID +USER")
    vm.keys("q")
    vm.wait(PROMPT)

    vm.type("nano file.txt")
    vm.keys("Enter")
    vm.wait(r"GNU nano(.|\n)*The first line(.|\n)*\^X")
    vm.keys("C-x")
    vm.wait(PROMPT)
    vm.run("export TERM=vt220")


def paste(vm):
    """More than the 1 MiB that `tivisor console` keeps, into a bash with bracketed paste."""
    lines = "".join(f"echo {number:06} >>pasted\n" for number in range(60000))
    expect(len(lines) > 1 << 20, "too short")
    vm.run("rm -f pasted")
    vm.tmux("load-buffer", "-", data=lines.encode())
    vm.tmux("paste-buffer", "-p", "-r")
    vm.wait("the guest does not read its input", 300)
    vm.wait("the guest gets what you type again", 600)
    vm.keys("C-c")
    vm.wait(r"\^C\n", 300)
    # The prompt is now above the messages, until the next command clears the screen.
    expect("NOTHING" in vm.run("ls pasted 2>/dev/null || echo NOTHING", 300), "bash ran the text")
    # A short one still works afterwards, and also waits for Enter.
    vm.tmux("load-buffer", "-", data=b"echo one; \\\necho two")
    vm.tmux("paste-buffer", "-p", "-r")
    vm.keys("Enter")
    vm.wait(r"\none\ntwo\n")


def reboot(vm):
    """The connection stays when the guest restarts, and the menu starts another entry."""
    def restart():
        vm.type("clear; sudo reboot")
        vm.keys("Enter")
    vm.menu(restart)
    screen = vm.screen()
    expect(re.search(r"┌─{76}┐\n(.*│\n)+ └─{76}┘", screen), "the frame is broken")
    vm.keys("Enter")
    vm.login()


def older_kernel(vm):
    vm.menu(lambda: vm.command("reset"))
    vm.keys("Down")
    vm.wait(r"\*Advanced options")
    vm.keys("Enter")
    vm.wait(r"\*Ubuntu, with Linux 6.8.0-\d+-generic +│")
    # Each kernel has one entry for normal use, and one for recovery.
    vm.keys("Down", "Down")
    vm.wait(r"\*Ubuntu, with Linux 6.8.0-100-generic +│")
    vm.keys("Enter")
    vm.login()
    expect("vmlinuz-6.8.0-100-generic" in vm.run("cat /proc/cmdline"), "another kernel")


def edit(vm, how, text):
    """Adds text to the arguments of the kernel, and starts it."""
    vm.menu(how)
    vm.keys("e")
    vm.wait("setparams 'Ubuntu'")
    for _ in range(40):
        vm.keys("Down")
        # The editor does not show where the cursor is, but a character appears there. When it does, the editor
        # has done all that the keys before it mean.
        vm.type("@")
        line = re.search(r"@.*", vm.wait("@"))[0]
        vm.keys("BSpace")
        until(lambda: "@" not in vm.screen(), "line without the character")
        # While the editor still draws this line again, one of the two can be wrong, but not both.
        if re.search(r"@\s*linux\s|\s/vmlinuz", line):
            break
    else:
        raise Failed("no line with the kernel")
    vm.keys("C-e")
    vm.type(f" {text}XY")

    def line_ends_with(end):
        line = re.sub(r"\\?│\n *│", "", vm.screen())
        return re.search(rf"console=ttyS0 {re.escape(end)} *(│|$)", line)
    until(lambda: line_ends_with(f"{text}XY"), "text in the line of the kernel")
    vm.keys("BSpace", "BSpace")
    until(lambda: line_ends_with(text), "line without the last two characters")
    vm.keys("C-x")


def rescue(vm):
    edit(vm, lambda: vm.command("reset"), "systemd.unit=rescue.target")
    vm.wait(r"Press Enter for maintenance", 300)
    vm.keys("Enter")
    vm.wait(ROOT_PROMPT)
    expect("rescue.target" in vm.run("cat /proc/cmdline", prompt=ROOT_PROMPT), "no such argument")
    screen = vm.run("systemctl is-active rescue.target", prompt=ROOT_PROMPT)
    expect(re.match(r"active\n", screen), "no rescue")
    # The normal system, without another restart.
    vm.type("exit")
    vm.keys("Enter")
    vm.login()


def forgotten_password(vm):
    edit(vm, lambda: vm.command("reset"), "init=/bin/bash")
    prompt = r"root@\(none\):/# *$"
    vm.wait(prompt, 300)
    vm.run("mount -o remount,rw /", prompt=prompt)
    vm.type("passwd ubuntu")
    vm.keys("Enter")
    vm.wait("New password: *$")
    vm.password = "an0ther-passw0rd"
    vm.type(vm.password)
    vm.keys("Enter")
    vm.wait("Retype new password: *$")
    vm.type(vm.password)
    vm.keys("Enter")
    vm.wait("password updated successfully")
    vm.run("sync; mount -o remount,ro /", prompt=prompt)
    vm.command("reset")
    vm.login()


def firmware(vm):
    """The menus of the firmware, in another VM without a boot loader."""
    del vm
    directory = tempfile.mkdtemp(prefix="tivisor-console.")
    empty = None
    try:
        with open(directory + "/empty.raw", "wb") as file:
            file.truncate(64 << 20)
        empty = Console(directory, ["--disk", directory + "/empty.raw"])
        empty.connect()
        empty.wait("Press any key to enter the Boot Manager Menu", 300)
        empty.keys("Enter")
        empty.wait_until_still(r"┌─{33}┐\n +│ +Please select boot device: +│\n")
        empty.keys("Down", "Enter")
        empty.wait_until_still(r"► Boot Manager\b")
        # From the language to the device manager, and then to the boot manager.
        empty.keys("Down")
        empty.wait_until_still(r"► Boot Manager\b")
        empty.keys("Down", "Enter")
        empty.wait(r"│ +Boot Manager +│\n(.|\n)*Esc=Exit")
        empty.keys("Escape")
        empty.wait(r"► Boot Manager\b")
        empty.leave()
    except Failed as error:
        raise Failed(f"{error}\n{empty.screen() if empty else ''}") from error
    finally:
        if empty:
            empty.end()
        shutil.rmtree(directory)


def trim(vm):
    """The guest gives back the space of a file that it has deleted."""
    def used():
        return os.stat(vm.directory + "/disk.raw").st_blocks * 512 >> 20

    vm.run("sudo dd if=/dev/urandom of=/var/large bs=1M count=300 conv=fsync 2>/dev/null", 300)
    before = used()
    screen = vm.run("sudo rm /var/large; sync; sudo fstrim / && echo TRIMMED", 300)
    expect("TRIMMED" in screen, "fstrim does not work")
    after = used()
    # The guest can write other files at the same time.
    expect(before - after > 250, f"the disk has used {before} MiB, and still uses {after} MiB")


def move(vm):
    """The VM continues in another process: in the shell, in the menus, and while it starts."""
    vm.run("cat /proc/sys/kernel/random/boot_id >/tmp/boot; echo kept | sudo tee /var/kept; sync")
    trim(vm)
    # It ends half a minute after the start, and then clears the line with the prompt.
    vm.run("while systemctl is-active -q systemd-fsckd; do sleep 1; done", 300)
    vm.run("(while sleep 0.1; do echo >>/tmp/ticks; done) & true")
    for _ in range(3):
        vm.move()
        screen = vm.run("cmp /tmp/boot /proc/sys/kernel/random/boot_id && echo SAME")
        expect("SAME" in screen, "the guest has started again")
        screen = vm.run("a=$(wc -l </tmp/ticks); sleep 2; b=$(wc -l </tmp/ticks);"
                        " [ $b -gt $a ] && echo RUNS")
        expect("RUNS" in screen, "a program does not continue")
        screen = vm.run("sudo dmesg --level emerg,alert,crit,err | grep -ci 'corrupt\\|ext4\\|i/o'")
        expect(re.search(r"^0$", screen, re.MULTILINE), "the kernel reports errors")
    trim(vm)
    # A restart after the restore, from the image in the saved data.
    vm.menu(lambda: vm.command("reset"))
    vm.move()
    # The menu does not draw itself again, but it takes the keys.
    vm.keys("Down")
    vm.wait(r"\*Advanced options")
    vm.keys("Enter")
    vm.wait(r"\*Ubuntu, with Linux 6.8.0-\d+-generic +│")
    vm.move()
    vm.keys("Enter")
    vm.login()
    expect("kept" in vm.run("cat /var/kept"), "a file is lost")
    # At moments that differ each time: the firmware, the boot loader and the start of the kernel.
    before = len(vm.output())
    vm.command("reset")
    for _ in range(8):
        # The moments are what this tests. Each of them is good.
        time.sleep(0.7)
        vm.move()
    # The guest can print its prompt just before the last connection, which then does not show it.
    # After Enter, it prints it again.
    def prompts():
        return vm.output()[before:].count("try-ubuntu login: ")
    until(prompts, "prompt of the guest that starts")
    # The guest has thrown away all earlier keys before its prompt.
    printed = prompts()
    vm.keys("Enter")
    until(lambda: prompts() > printed, "second prompt after Enter")
    vm.login(prompt=r"try-ubuntu login:")


def reset_in_editor(vm):
    """vim changes what the arrow keys send, and a reset gives it no chance to undo that."""
    vm.type("TERM=xterm-256color vim /etc/hosts")
    vm.keys("Enter")
    vm.wait(r"127\.0\.0\.1 localhost(.|\n)*All$")
    vm.menu(lambda: vm.command("reset"))
    vm.keys("Down")
    vm.wait(r"\*Advanced options")
    vm.keys("Up", "Enter")
    vm.login()


def leave(vm):
    """The login stays after leaving, and the terminal is as before."""
    vm.type("cd /var; clear")
    vm.keys("Enter")
    # Leaving throws away the keys that the guest has not read.
    vm.wait(r"^ubuntu@try-ubuntu:/var\$ *$")
    vm.leave()
    vm.type("clear; stty -a | grep -o ' [-]*icanon\\| [-]*echo '")
    vm.keys("Enter")
    vm.wait(r"^ icanon\n echo\nHOST>$")
    vm.connect()
    vm.keys("Enter")
    vm.wait(r"ubuntu@try-ubuntu:/var\$ *$")
    vm.type("exit")
    vm.keys("Enter")
    vm.login()
    vm.type("sudo poweroff")
    vm.keys("Enter")
    vm.wait(r"the VM has ended(.|\n)*LEFT 0\nHOST>$", 300)
    expect(vm.vm.wait(300) == 0, "wrong exit code of the VM")


PARTS = [first_login, shell, editors, paste, reboot, older_kernel, rescue, forgotten_password]
PARTS += [firmware, move, reset_in_editor, leave]


def main():
    arguments = sys.argv[1:]
    keep = "--keep" in arguments
    names = [argument for argument in arguments if argument != "--keep"]
    known = {part.__name__: part for part in PARTS}
    if any(name not in known for name in names):
        sys.exit(f"usage: {sys.argv[0]} [--keep] [PART...]\nparts: {' '.join(known)}")
    missing = [path for path in (TIVISOR, FIRMWARE) if not os.path.exists(path)]
    missing += [] if shutil.which("tmux") else ["tmux"]
    if missing:
        sys.exit(f"error: missing: {' '.join(missing)}")
    # The kernel limits the path of a socket to 107 bytes. This is the longest one here.
    longest = tempfile.gettempdir() + "/tivisor-console.12345678/api/socket"
    if len(os.fsencode(longest)) > 107:
        sys.exit("error: the path of the directory for temporary files is too long for sockets\n"
                 f"hint: TMPDIR=/tmp {sys.argv[0]}")
    # The first part is always necessary.
    parts = [part for part in PARTS if not names or part is first_login or part.__name__ in names]

    # So that `finally` also cleans up after a signal.
    for number in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(number, lambda *_: sys.exit(1))
    directory = tempfile.mkdtemp(prefix="tivisor-console.")
    vm = None
    part = None
    success = False
    try:
        subprocess.run([ROOT + "/scripts/try-ubuntu.sh", "--create", directory], check=True)
        vm = Console(directory, ["--disk-with", "discard,file=" + directory + "/disk.raw"]
                     + ["--read-only-disk", directory + "/seed.iso"])
        with open(directory + "/console-password") as file:
            vm.password = file.read().strip()
        for part in parts:
            print(f"{part.__name__} ...", flush=True)
            start = time.monotonic()
            part(vm)
            print(f"    ok, {time.monotonic() - start:.0f} seconds", flush=True)
        success = True
    except (Failed, subprocess.CalledProcessError) as error:
        print(f"FAILED: {part.__name__ if part else 'start'}: {error}")
        if vm:
            print("--- the screen\n" + vm.screen() + "\n--- the messages of tivisor")
            with open(vm.messages) as file:
                print(file.read())
            print("--- the end of the serial output\n" + vm.output()[-3000:])
    finally:
        if keep and vm:
            print(f"The VM is in {directory}. Use: tmux -S {directory}/tmux attach")
        else:
            if vm:
                vm.end()
            shutil.rmtree(directory)
    sys.exit(0 if success else 1)


if __name__ == "__main__":
    main()
