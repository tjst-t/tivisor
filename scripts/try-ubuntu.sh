#!/bin/sh
# Runs an official Ubuntu cloud image with TiVisor, and connects to it with SSH or at its serial
# console.
# docs/try-ubuntu.md explains how to use this, and what does not work yet.
#
# The VM starts UEFI firmware, which starts the boot loader and the kernel of the disk. With
# --direct, TiVisor loads a downloaded kernel instead, and needs no firmware.
#
# The VM is connected to a tap in a new network namespace, which ends with the VM. The network of
# the host does not change, and the guest cannot reach any network by itself. The script uses a
# user namespace if the host allows that. Otherwise it uses sudo, after saying so, and only to
# create the namespace and the tap. TiVisor and SSH run without privileges.
set -eu

# With another release, also change the version of the kernel in docs/try-ubuntu.md.
release=release-20261213
url=https://cloud-images.ubuntu.com/releases/noble/$release
name=ubuntu-24.04-server-cloudimg-amd64
# From the signed files SHA256SUMS and unpacked/SHA256SUMS of this release.
image_sum=ce8aacfc51dca2628edf87901336f21d0443bb9961d8523e727f33d76c2c77e2
kernel_sum=83c9ad01c3198d234cdf451e416bb10f969c369b04855be1b5bcf9133b0c13cd
initramfs_sum=96de9cf0abbc861b4e1ef1655f9bc76cf026a89a471a6ccac37485242921150d
mac=52:54:00:12:34:56

usage() {
    cat <<'END'
Usage: scripts/try-ubuntu.sh <command>

Commands:
  start [--direct] [CPUS [MEMORY_MIB]]
                             Run the VM and show its serial output, until its power is off.
                             The default is 2 vCPUs and 2048 MiB. The first start downloads
                             Ubuntu and creates the disk. The VM starts with UEFI, or with
                             --direct from a downloaded kernel, not the one on the disk.
  ssh [COMMAND]              Log in to the running VM, or run a command in it. Waits until
                             the VM is ready.
  console [--take-over]      Connect this terminal to the serial port of the running VM, also
                             if SSH does not work. Waits until the VM has started. Ctrl+] and
                             then q leaves it. --take-over closes the connection of another
                             terminal.
  save                       Save the running VM with everything in its memory, and end it
  restore                    Continue the saved VM, like start
  remove                     Delete the disk, the keys, the password and the saved data of the
                             VM, but not the download
END
}

fail() {
    echo "error: $*" >&2
    exit 1
}

# Fails if commands are missing, and lists all of them.
need() {
    missing=
    for command in "$@"; do
        command -v "$command" >/dev/null || missing="$missing $command"
    done
    [ -z "$missing" ] || fail "commands are missing:$missing"
}

# Waits until a process in the background has ended, and stores its exit code in $code. A signal
# with a trap ends `wait` early, with a different code.
wait_for() {
    while :; do
        code=0
        wait "$1" || code=$?
        [ -d "/proc/$1" ] || break
    done
    # The process can end just after such a signal. The code is 127 if the shell has forgotten it.
    last=0
    wait "$1" 2>/dev/null || last=$?
    [ "$last" -eq 127 ] || code=$last
}

# Takes the two locks for commands that change files of the VM. A start keeps the first one, as
# descriptor 8, until the VM has ended. The part in the namespace has the second one, which stays
# if the shell of the start is killed. The programs that this shell starts inherit the locks, so
# these also cover programs that still write to the files after a signal has ended the shell.
# The third one keeps `save` from giving its files a name in the meantime. `launch` releases it,
# because `save` needs it while the VM runs.
#
# This waits a little, because is_locked() has the locks for a moment. So everything that depends on
# the files of the VM has to be checked after this.
lock_files() {
    exec 6>save.lock 8>start.lock 9>lock
    flock --timeout 2 8 && flock --timeout 2 9 || fail "the VM is running, or a start prepares it"
    flock --nonblock 6 || fail "a save has not ended yet. Try again when its terminal says so"
}

# Whether another command has this lock. This takes it for a moment, but shared, so that several can
# look at the same time. Without an answer, nobody may take it for one of the two states.
is_locked() {
    answer=0
    flock --shared --nonblock "$1" true || answer=$?
    case $answer in
    0) return 1 ;;
    1) ;;
    *) fail "nobody can tell whether the VM runs, because flock cannot use $directory/$1" ;;
    esac
}

# Whether the socket is there. That of TiVisor exists a moment before it accepts connections, so this
# asks too.
is_ready() {
    [ -S "$1" ] || return 1
    [ "$1" != "$api" ] || "$tivisor" status --api "$api" >/dev/null 2>&1
}

# Waits until the VM has started, which creates this socket. A start has one of the locks from the
# beginning until its VM has ended, also while it downloads, so this ends if the start does.
wait_for_vm() {
    cd "$directory" 2>/dev/null || fail "there is no VM. Run: scripts/try-ubuntu.sh start"
    told=
    tries=0
    until is_locked lock && is_ready "$1"; do
        is_locked start.lock || is_locked lock ||
            fail "the VM is not running. Run: scripts/try-ubuntu.sh start"
        # With this file, the preparation is over, and the socket only needs a moment. If it does not
        # come, something is wrong.
        [ ! -s pid ] || tries=$((tries + 1))
        [ "$tries" -lt 150 ] || fail "the VM has started, but $directory/$1 does not work"
        [ -n "$told" ] || echo "The VM has not started yet, so this waits for it. Ctrl-C ends this." >&2
        told=yes
        sleep 0.2
    done
}

# Prints a path of this VM for a command that somebody can copy.
quoted() {
    printf "'%s'" "$(printf '%s' "$directory/$1" | sed "s/'/'\\\\''/g")"
}

script=$(cd "$(dirname "$0")" && pwd)/$(basename "$0")
root=$(cd "$(dirname "$script")/.." && pwd)
# In the archive of a release, the program is in bin/.
tivisor=$root/bin/tivisor
[ -x "$tivisor" ] || tivisor=$root/target/release/tivisor
firmware=$root/.tmp/firmware/OVMF.fd
directory=$root/.tmp/try-ubuntu
downloads=$directory/download
# The socket of the management API. It has its own directory, because TiVisor keeps the permission
# to remove files there while the VM runs. Relative, because the path of a socket must be short.
api=api/socket

# The part in the namespace that needs privileges there. Arguments: how to drop them ("user" or
# "root"), the IDs of the user and the group, the network namespace of the host, "start" or "restore",
# how to boot ("uefi" or "direct"), the number of vCPUs, and the RAM in MiB.
if [ "${1-}" = --in-namespace ]; then
    kind=$2
    user=$3
    group=$4
    # Make sure that this is not the network of the host. Its interfaces do not tell that: some
    # hosts have drivers that add interfaces for tunnels to every new namespace.
    [ -n "$5" ] && [ "$(readlink /proc/self/ns/net)" != "$5" ] || fail "the namespace is not new"
    ip link set lo up
    ip tuntap add tap0 mode tap user "$user" vnet_hdr
    ip link set tap0 addrgenmode none
    ip address add 10.0.0.1/24 dev tap0
    ip link set tap0 up
    set -- "$script" --run "$6" "$7" "$8" "$9"
    if [ "$kind" = root ]; then
        # The groups of the user can be necessary for /dev/kvm.
        set -- --reuid "$user" --regid "$group" --init-groups "$@"
    fi
    exec setpriv --inh-caps=-all --ambient-caps=-all --bounding-set=-all --no-new-privs "$@"
fi

# The part in the namespace without privileges. Arguments: "start" or "restore", how to boot, the
# number of vCPUs, and the RAM.
# This shell stays until TiVisor has ended, because it holds the lock that says that the VM is
# running. TiVisor does not get the lock, and may close whatever it inherits.
if [ "${1-}" = --run ]; then
    [ "$(id -u)" -ne 0 ] || fail "TiVisor must not run as root"
    grep -q '^CapEff:[[:space:]]*0*$' /proc/self/status || fail "there are capabilities left"
    cd "$directory"
    vm=
    signal=
    # SIGHUP and SIGQUIT would end TiVisor without asking the guest to turn its power off. After
    # SIGHUP, which means that the terminal has gone, it does ask. SIGQUIT stays a way to skip that.
    trap 'signal=TERM; pass_on' TERM HUP
    trap 'signal=INT; pass_on' INT
    trap 'signal=QUIT; pass_on' QUIT
    pass_on() {
        [ -n "$vm" ] || return 0
        # Signals are lost while the new process is still a copy of this shell. This usually takes
        # some milliseconds. The limit is for a process that has already failed.
        for _ in 1 2 3 4 5 6 7 8 9 10; do
            case $(cat "/proc/$vm/comm" 2>/dev/null) in
            '' | tivisor*) break ;;
            esac
            sleep 0.1
        done
        kill -s "$signal" "$vm" 2>/dev/null || :
    }
    # The start has released the lock just before this. A short wait, because `ssh` holds it for a
    # moment to see whether the VM is running.
    exec 9>lock
    flock --timeout 5 9 || fail "the VM is already running"
    [ -f disk.raw ] && [ -f seed.iso ] || fail "the VM was removed during the start"
    [ "$2" = restore ] || { [ ! -e saved ] && [ ! -e saving ]; } ||
        fail "there is a saved VM now. Run this again"
    echo $$ >pid
    # A socket in the file system connects the SSH client outside of the namespace with the guest.
    # It retries until the guest is ready.
    # TiVisor does not start if there is a file at the path of its socket, and leaves the socket
    # there if it is killed. The lock says that no other VM uses it.
    rm -f ssh.sock "$api"
    mkdir -p -m 700 api
    setsid setpriv --pdeathsig TERM socat UNIX-LISTEN:ssh.sock,fork,mode=600 \
        TCP:10.0.0.2:22,connect-timeout=2,retry=240,interval=0.5 \
        </dev/null >socat.log 2>&1 8>&- 9>&- &
    socat=$!
    command=$2
    boot=$3
    cpus=$4
    memory=$5
    if [ "$boot" = direct ]; then
        set -- --kernel "$downloads/$name-vmlinuz-generic" \
            --initramfs "$downloads/$name-initrd-generic" \
            --cmdline "root=LABEL=cloudimg-rootfs ro console=ttyS0 panic=-1"
    elif [ "$command" = start ]; then
        set -- --firmware "$firmware"
    else
        set --
    fi
    if [ "$command" = start ]; then
        set -- run "$@" --cpus "$cpus" --memory-mib "$memory"
    else
        # Under this name, nothing uses the data a second time, also after a crash.
        mv -T saved restored
        sync .
        set -- restore restored "$@"
    fi
    # In its own session, TiVisor gets each signal once: from this shell, and not also from the
    # terminal. The shell ignores SIGINT for commands in the background, which `env` undoes.
    env --default-signal=INT,QUIT setsid setpriv --pdeathsig TERM \
        "$tivisor" "$@" --disk-with discard,file=disk.raw --read-only-disk seed.iso \
        --nic "tap0,$mac" --api "$api" </dev/null 8>&- 9>&- &
    vm=$!
    [ -z "$signal" ] || pass_on
    wait_for "$vm"
    # Also the processes for open connections, which are in the same group. They have no data to
    # save. The group does not exist yet if TiVisor has failed very early.
    kill -s KILL -- "-$socat" 2>/dev/null || kill -s KILL "$socat" 2>/dev/null || :
    wait "$socat" 2>/dev/null || :
    rm -f ssh.sock pid "$api"
    if [ "$command" = restore ]; then
        case $code in
        # Only with these, the guest has certainly not run.
        1 | 2)
            mv -T restored saved
            echo "The VM was not restored. The saved data is as before, so you can try it again." >&2
            ;;
        # The guest has run, so nothing can use the data any more.
        0) rm -rf restored ;;
        esac
    fi
    exit "$code"
fi

# Arguments: name of the file, its checksum, its URL.
fetch() {
    # scripts/console-tests.py can download at the same time as a start.
    exec 7<"$downloads"
    flock 7
    fetch_alone "$@"
    exec 7<&-
}
fetch_alone() {
    if [ -f "$downloads/$1" ]; then
        echo "$2  $downloads/$1" | sha256sum --check --status && return
        echo "The file $downloads/$1 is damaged, so this downloads it again."
    fi
    echo "Downloading $3"
    progress=--silent
    [ ! -t 2 ] || progress=--progress-bar
    curl --fail --show-error --location "$progress" --output "$downloads/partial" "$3"
    echo "$2  $downloads/partial" | sha256sum --check --status || fail "wrong checksum of $3"
    mv "$downloads/partial" "$downloads/$1"
}

# What a VM with --direct needs.
fetch_kernel() {
    fetch "$name-vmlinuz-generic" "$kernel_sum" "$url/unpacked/$name-vmlinuz-generic"
    fetch "$name-initrd-generic" "$initramfs_sum" "$url/unpacked/$name-initrd-generic"
}

# Creates the keys, the password, the configuration for cloud-init and the disk, in the current
# directory.
create() {
    fetch "$name.img" "$image_sum" "$url/$name.img"
    echo "Creating the VM in $(pwd)"
    rm -rf seed
    mkdir seed
    rm -f id_ed25519 id_ed25519.pub host_key host_key.pub
    ssh-keygen -q -t ed25519 -N '' -C try-ubuntu -f id_ed25519
    # The key of the guest is created here too, so the first connection already verifies it.
    ssh-keygen -q -t ed25519 -N '' -C try-ubuntu -f host_key
    echo "try-ubuntu $(cat host_key.pub)" >known_hosts
    # The password is only for the serial console: SSH accepts none. The image has none either, so
    # without this nobody could log in at the console. The letters are easy to tell apart. The guest
    # only gets a hash.
    LC_ALL=C tr -dc a-km-np-z2-9 </dev/urandom | head -c 12 >console-password
    echo >>console-password
    password_hash=$(openssl passwd -6 -stdin <console-password)
    # With RemoteForward, apt in the guest uses this SSH client as a proxy. The guest can open
    # connections to the servers of PermitRemoteOpen, and to nothing else.
    cat >ssh_config <<'END'
Host try-ubuntu
    User ubuntu
    IdentityFile id_ed25519
    IdentitiesOnly yes
    IdentityAgent none
    PasswordAuthentication no
    HostKeyAlias try-ubuntu
    UserKnownHostsFile known_hosts
    GlobalKnownHostsFile none
    StrictHostKeyChecking yes
    UpdateHostKeys no
    ProxyCommand socat - UNIX-CONNECT:ssh.sock,retry=5,interval=0.2
    ConnectTimeout 120
    ServerAliveInterval 5
    ServerAliveCountMax 3
    RemoteForward 127.0.0.1:1080
    PermitRemoteOpen archive.ubuntu.com:80 security.ubuntu.com:80
END
    cat >seed/meta-data <<'END'
instance-id: try-ubuntu
local-hostname: try-ubuntu
END
    cat >seed/network-config <<END
version: 2
ethernets:
  nic0:
    match: {macaddress: "$mac"}
    addresses: [10.0.0.2/24]
END
    # snapd cannot reach its server, and then needs 30 seconds to stop. TiVisor waits only that
    # long for the guest after Ctrl-C. Automatic updates are off, because they would block apt
    # during the first connection. The image has a boot menu without any time to press a key, so
    # this changes that. It has an effect from the second start on. The settings of SSH end the
    # connections from before a save soon after the restore. Otherwise they would keep the port that apt
    # uses. The text for the login prompt is there because the output of the guest hides what `console`
    # prints before it.
    cat >seed/user-data <<END
#cloud-config
ssh_authorized_keys:
  - $(cat id_ed25519.pub)
ssh_keys:
  ed25519_public: $(cat host_key.pub)
  ed25519_private: |
$(sed 's/^/    /' host_key)
ssh_pwauth: false
chpasswd:
  expire: false
  users:
    - {name: ubuntu, type: hash, password: "$password_hash"}
bootcmd:
  - [systemctl, mask, --now, snapd.service, snapd.socket, snapd.seeded.service]
write_files:
  - path: /etc/apt/apt.conf.d/90try-ubuntu
    content: |
      Acquire::http::Proxy "socks5h://127.0.0.1:1080";
      APT::Periodic::Enable "0";
  - path: /etc/ssh/sshd_config.d/90-try-ubuntu.conf
    content: |
      ClientAliveInterval 1
      ClientAliveCountMax 15
  - path: /etc/default/grub.d/90-try-ubuntu.cfg
    content: |
      GRUB_TIMEOUT_STYLE=menu
      GRUB_TIMEOUT=5
      GRUB_RECORDFAIL_TIMEOUT=5
  - path: /etc/issue.d/try-ubuntu.issue
    content: |
      The user is ubuntu. The password is on the host, in .tmp/try-ubuntu/console-password
runcmd:
  - [update-grub]
  - [sync]
END
    genisoimage -quiet -output seed.iso -volid cidata -joliet -rock seed
    rm -rf seed host_key
    qemu-img convert -f qcow2 -O raw "$downloads/$name.img" disk.partial
    # Only what the guest writes uses space on the host. Ubuntu extends its file system itself.
    truncate --size 10G disk.partial
    mv disk.partial disk.raw
}

# What `start` and `restore` need. Then takes the locks.
prepare() {
    need curl flock genisoimage ip openssl qemu-img setpriv setsid sha256sum socat ssh ssh-keygen \
        unshare
    [ -x "$tivisor" ] || fail "there is no $tivisor. Run: cargo build --release"
    "$tivisor" check >/dev/null || fail "this host cannot run TiVisor. Run: $tivisor check"
    # Before the download. This only opens it, and must not create it.
    { [ -e /dev/net/tun ] && (: <>/dev/net/tun) 2>/dev/null; } ||
        fail "you cannot use /dev/net/tun, which the network of the VM needs. If it does not exist, run:
sudo modprobe tun
Otherwise your user needs the permission to read and write it. This shows who has it:
ls -l /dev/net/tun"
    umask 077
    mkdir -p "$downloads"
    cd "$directory"
    lock_files
    rm -f ssh.sock pid "$api"
}

# Arguments: how to boot, the number of vCPUs, and the RAM.
start() {
    [ "$1" = direct ] || [ -f "$firmware" ] ||
        fail "there is no UEFI firmware. Run scripts/build-firmware.sh, or start with --direct"
    prepare
    # The guest would change the disk, and the saved data would not match it any more.
    [ ! -e saved ] || fail "there is a saved VM. Run: scripts/try-ubuntu.sh restore
To give up what was in its memory, and start from its disk: rm -r $(quoted saved)"
    refuse_saving
    put_aside restored failed-restore
    tell_aside
    [ "$1" != direct ] || fetch_kernel
    [ -f disk.raw ] || create
    # `restore` needs the same.
    if [ "$1" = direct ]; then
        echo "direct $kernel_sum" >boot
    else
        echo uefi >boot
    fi
    echo "Starting the VM. To log in, run this in another terminal: scripts/try-ubuntu.sh ssh"
    echo "To use its serial port, also for the boot menu, run: scripts/try-ubuntu.sh console"
    launch start "$@"
}

restore() {
    prepare
    [ -e saved ] || refuse_saving
    [ -e saved ] || fail "there is no saved VM. Run: scripts/try-ubuntu.sh start"
    # Before anything changes, so that the saved data stay as they are if this fails.
    boot=
    old_kernel=
    { read -r boot old_kernel <boot; } 2>/dev/null || :
    case $boot in
    uefi) ;;
    # The files can be deleted, because they are only downloads. If they are there, they stay as they
    # are: this script can have a newer release than the one that has started the VM.
    direct)
        { [ -f "$downloads/$name-vmlinuz-generic" ] && [ -f "$downloads/$name-initrd-generic" ]; } ||
            fetch_kernel
        # An earlier version of this script did not write which kernel the VM was started with.
        new_kernel=$(sha256sum <"$downloads/$name-vmlinuz-generic")
        [ -z "$old_kernel" ] || [ "$old_kernel" = "${new_kernel%% *}" ] ||
            echo "The downloaded kernel is another one now. The guest gets it at its next restart."
        ;;
    *)
        fail "the file $directory/boot is missing or damaged. It says how the saved VM was started.
The saved VM is still there. If you started it with --direct: echo direct >$(quoted boot)
Otherwise: echo uefi >$(quoted boot)
Then run this again. If you chose the wrong one, the VM is not restored and its saved data stay as
they are. Then try the other one"
        ;;
    esac
    put_aside restored failed-restore
    tell_aside
    echo "Restoring the VM. To log in, run this in another terminal: scripts/try-ubuntu.sh ssh"
    # The saved VM has the number of vCPUs and the RAM.
    launch restore "$boot" 0 0
}

# Fails if a save was interrupted or has failed, and has left files. They are perhaps the only copy
# of the memory of the VM, and useless as soon as the VM changes its disk.
refuse_saving() {
    [ -e saving ] || return 0
    rmdir saving 2>/dev/null && return
    fail "the last save has not succeeded, or was interrupted, and its files are still there.
\"If a save fails\" in docs/try-ubuntu.md tells whether they can still be used. If the VM has run after
the save, or if you do not need what was in its memory: rm -r $(quoted saving)"
}

# Gives files another name that nobody can say whether they are still useful. For example, a restore
# was killed, perhaps before the guest ran. Arguments: the name, the first part of the new name. The
# new name is then in $aside, or nothing.
put_aside() {
    aside=
    [ -e "$1" ] || return 0
    rmdir "$1" 2>/dev/null && return
    aside=$2-$(date +%Y%m%d-%H%M%S)
    mv -T "$1" "$aside"
}
tell_aside() {
    [ -z "$aside" ] ||
        echo "This is probably not needed any more, but was not deleted: $directory/$aside" >&2
}

# Saves the VM and ends it. The files only get the name `saved` if both have succeeded, because
# otherwise the VM perhaps runs on and changes its disk.
save() {
    # Not two at once, because the second one would rename the files of the first.
    exec 7>save.lock
    flock --nonblock 7 || fail "another command saves the VM"
    [ ! -e saved ] || fail "$directory/saved exists already"
    # The files of an earlier save are still the only ones if this one fails.
    put_aside saving failed-save
    # Ctrl-C ends `tivisor save` if it is not too late, but not this shell: if the VM was saved, the
    # files must get their name.
    trap : HUP INT TERM
    code=0
    "$tivisor" save --api "$api" saving --terminate 7>&- || code=$?
    if [ "$code" -ne 0 ]; then
        rmdir saving 2>/dev/null || :
        [ -z "$aside" ] || [ -e saving ] || mv -T "$aside" saving
        echo "error: the VM was not saved and ended, tivisor save has ended with $code" >&2
        [ ! -e saving ] || echo "See \"If a save fails\" in docs/try-ubuntu.md" >&2
        exit "$code"
    fi
    mv -T saving saved
    sync .
    tell_aside
    # The first terminal has the lock until everything has ended.
    flock --timeout 120 start.lock true || fail "the VM is saved, but its process has not ended yet"
    echo "The VM is saved, now in $directory/saved. To continue it: scripts/try-ubuntu.sh restore"
}

# Runs the VM in a new network namespace. Arguments: "start" or "restore", and the ones of `start`.
launch() {
    set -- "$(id -u)" "$(id -g)" "$(readlink /proc/self/ns/net)" "$@"
    # The part in the namespace takes this lock again, because `sudo` would close it.
    exec 9>&- 6>&-
    if unshare --user --map-current-user --keep-caps --net ip link set lo up 2>/dev/null; then
        exec unshare --user --map-current-user --keep-caps --net \
            "$script" --in-namespace user "$@"
    fi
    echo "This host allows no user namespaces, so this uses sudo to create a network namespace."
    # This shell stays, because the user may not send signals to `sudo`. It passes them on to the
    # shell in the namespace. Ctrl-C arrives there through `sudo`, so this must not send it again.
    # It therefore also ignores a SIGINT that does not come from the terminal.
    sudo=
    signal=
    trap 'signal=TERM; pass_on' TERM HUP
    trap : INT QUIT
    pass_on() {
        [ -n "$sudo" ] || return 0
        # `sudo` may still ask for the password.
        while [ ! -s pid ] && [ -d "/proc/$sudo" ]; do sleep 0.2; done
        [ ! -s pid ] || kill -s "$signal" "$(cat pid)" 2>/dev/null || :
    }
    # The shell would replace the standard input of a command in the background.
    exec 3<&0
    env --default-signal=INT,QUIT sudo unshare --net "$script" --in-namespace root "$@" \
        <&3 3<&- 8>&- &
    sudo=$!
    [ -z "$signal" ] || pass_on
    wait_for "$sudo"
    exit "$code"
}

[ "$(id -u)" -ne 0 ] || fail "run this as a normal user"
case ${1-} in
start)
    shift
    boot=uefi
    if [ "${1-}" = --direct ]; then
        boot=direct
        shift
    fi
    [ $# -le 2 ] || fail "too many arguments. --direct must be the first one"
    # Checked before the download, which takes long.
    for number in "${1-2}" "${2-2048}"; do
        case $number in
        -*)
            usage >&2
            exit 2
            ;;
        '' | 0* | *[!0-9]*) fail "not a positive number: '$number'" ;;
        esac
    done
    memory=${2-2048}
    # The shell cannot compare numbers of any length.
    [ "$boot" = direct ] || [ ${#memory} -gt 3 ] || [ "$memory" -ge 256 ] ||
        fail "UEFI needs at least 256 MiB of RAM"
    start "$boot" "${1-2}" "${2-2048}"
    ;;
restore)
    [ $# -eq 1 ] || fail "there are no other arguments"
    restore
    ;;
save)
    [ $# -eq 1 ] || fail "there are no other arguments"
    need flock
    umask 077
    cd "$directory" 2>/dev/null || fail "there is no VM. Run: scripts/try-ubuntu.sh start"
    is_locked lock || fail "the VM is not running. Run: scripts/try-ubuntu.sh start"
    [ -S "$api" ] || fail "the VM has not started yet. Try again when the other terminal shows it"
    save
    ;;
ssh)
    shift
    need flock socat ssh
    wait_for_vm ssh.sock
    exec ssh -F ssh_config try-ubuntu "$@"
    ;;
console)
    shift
    need flock
    [ $# -eq 0 ] || [ "$*" = --take-over ] || fail "the only argument can be --take-over"
    wait_for_vm "$api"
    if [ -f console-password ]; then
        echo "The user is ubuntu. The password is in $directory/console-password"
    else
        echo "An earlier version of this script has created this VM, without a password. To log in"
        echo "here, first set one with SSH: scripts/try-ubuntu.sh ssh, and then: sudo passwd ubuntu"
    fi
    exec "$tivisor" console --api "$api" "$@"
    ;;
# For scripts/console-tests.py: creates a VM in another directory, and does not start it.
--create)
    need curl flock genisoimage openssl qemu-img sha256sum ssh-keygen
    umask 077
    mkdir -p "$downloads"
    cd "$2"
    create
    ;;
remove)
    cd "$directory" 2>/dev/null || fail "there is no VM"
    lock_files
    put_aside saving failed-save
    rm -rf seed api saved restored
    rm -f disk.raw disk.partial seed.iso console-password id_ed25519 id_ed25519.pub host_key \
        host_key.pub known_hosts ssh_config ssh.sock pid socat.log boot
    echo "The download is still in $downloads"
    # Perhaps the only copy of the memory of a VM, so not without a question.
    for old in failed-save-* failed-restore-*; do
        [ ! -e "$old" ] || echo "Not deleted: $directory/$old"
    done
    ;;
help | --help)
    usage
    ;;
*)
    usage >&2
    exit 2
    ;;
esac
