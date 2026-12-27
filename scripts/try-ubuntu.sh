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
                             if SSH does not work. Ctrl+] and then q leaves it. --take-over
                             closes the connection of another terminal.
  remove                     Delete the disk, the keys and the password of the VM, but not
                             the download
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
lock_files() {
    exec 8>start.lock 9>lock
    flock --nonblock 8 && flock --nonblock 9 || fail "the VM is running, or a start prepares it"
}

script=$(cd "$(dirname "$0")" && pwd)/$(basename "$0")
root=$(cd "$(dirname "$script")/.." && pwd)
tivisor=$root/target/release/tivisor
firmware=$root/.tmp/firmware/OVMF.fd
directory=$root/.tmp/try-ubuntu
downloads=$directory/download
# The socket of the management API. It has its own directory, because TiVisor keeps the permission
# to remove files there while the VM runs. Relative, because the path of a socket must be short.
api=api/socket

# The part in the namespace that needs privileges there. Arguments: how to drop them ("user" or
# "root"), the IDs of the user and the group, the network namespace of the host, how to boot ("uefi"
# or "direct"), the number of vCPUs, and the RAM in MiB.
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
    set -- "$script" --run "$6" "$7" "$8"
    if [ "$kind" = root ]; then
        # The groups of the user can be necessary for /dev/kvm.
        set -- --reuid "$user" --regid "$group" --init-groups "$@"
    fi
    exec setpriv --inh-caps=-all --ambient-caps=-all --bounding-set=-all --no-new-privs "$@"
fi

# The part in the namespace without privileges. Arguments: how to boot, the number of vCPUs, and
# the RAM.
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
    cpus=$3
    memory=$4
    if [ "$2" = direct ]; then
        set -- --kernel "$downloads/$name-vmlinuz-generic" \
            --initramfs "$downloads/$name-initrd-generic" \
            --cmdline "root=LABEL=cloudimg-rootfs ro console=ttyS0 panic=-1"
    else
        set -- --firmware "$firmware"
    fi
    # In its own session, TiVisor gets each signal once: from this shell, and not also from the
    # terminal. The shell ignores SIGINT for commands in the background, which `env` undoes.
    env --default-signal=INT,QUIT setsid setpriv --pdeathsig TERM \
        "$tivisor" run "$@" --cpus "$cpus" --memory-mib "$memory" \
        --disk disk.raw --read-only-disk seed.iso --nic "tap0,$mac" --api "$api" \
        </dev/null 8>&- 9>&- &
    vm=$!
    [ -z "$signal" ] || pass_on
    wait_for "$vm"
    # Also the processes for open connections, which are in the same group. They have no data to
    # save. The group does not exist yet if TiVisor has failed very early.
    kill -s KILL -- "-$socat" 2>/dev/null || kill -s KILL "$socat" 2>/dev/null || :
    wait "$socat" 2>/dev/null || :
    rm -f ssh.sock pid "$api"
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
    ProxyCommand socat - UNIX-CONNECT:ssh.sock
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
    # this changes that. It has an effect from the second start on. The text for the login prompt is
    # there because the output of the guest hides what `console` prints before it.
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

start() {
    need curl flock genisoimage ip openssl qemu-img setpriv setsid sha256sum socat ssh ssh-keygen \
        unshare
    [ "$1" = direct ] || [ -f "$firmware" ] ||
        fail "there is no UEFI firmware. Run scripts/build-firmware.sh, or start with --direct"
    [ -x "$tivisor" ] || fail "there is no $tivisor. Run: cargo build --release"
    "$tivisor" check >/dev/null || fail "this host cannot run TiVisor. Run: $tivisor check"
    umask 077
    mkdir -p "$downloads"
    cd "$directory"
    lock_files
    rm -f ssh.sock pid "$api"
    if [ "$1" = direct ]; then
        fetch "$name-vmlinuz-generic" "$kernel_sum" "$url/unpacked/$name-vmlinuz-generic"
        fetch "$name-initrd-generic" "$initramfs_sum" "$url/unpacked/$name-initrd-generic"
    fi
    [ -f disk.raw ] || create
    echo "Starting the VM. To log in, run this in another terminal: scripts/try-ubuntu.sh ssh"
    echo "To use its serial port, also for the boot menu, run: scripts/try-ubuntu.sh console"
    set -- "$(id -u)" "$(id -g)" "$(readlink /proc/self/ns/net)" "$@"
    # The part in the namespace takes this lock again, because `sudo` would close it.
    exec 9>&-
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
ssh)
    shift
    need flock socat ssh
    cd "$directory" 2>/dev/null || fail "there is no VM. Run: scripts/try-ubuntu.sh start"
    ! flock --nonblock lock true || fail "the VM is not running. Run: scripts/try-ubuntu.sh start"
    [ -S ssh.sock ] || fail "the VM has not started yet. Try again when the other terminal shows it"
    exec ssh -F ssh_config try-ubuntu "$@"
    ;;
console)
    shift
    need flock
    [ $# -eq 0 ] || [ "$*" = --take-over ] || fail "the only argument can be --take-over"
    cd "$directory" 2>/dev/null || fail "there is no VM. Run: scripts/try-ubuntu.sh start"
    ! flock --nonblock lock true || fail "the VM is not running. Run: scripts/try-ubuntu.sh start"
    [ -S "$api" ] || fail "the VM has not started yet, or an earlier version of this script did it"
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
    rm -rf seed api
    rm -f disk.raw disk.partial seed.iso console-password id_ed25519 id_ed25519.pub host_key \
        host_key.pub known_hosts ssh_config ssh.sock pid socat.log
    echo "The download is still in $downloads"
    ;;
help | --help)
    usage
    ;;
*)
    usage >&2
    exit 2
    ;;
esac
